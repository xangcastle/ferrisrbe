//! CAS backend over a remote REAPI `ContentAddressableStorage` and
//! `ByteStream` service, such as `bazel-remote`.
//!
//! Lookups degrade instead of failing: a failed existence check or read is
//! reported as a missing blob, which callers resolve by uploading or
//! executing again. Writes surface their errors.
//!
//! Lookups and reads are idempotent, so a transport failure (the connection
//! reset or closed with a GOAWAY, as during a rollout of the server) is
//! retried [`READ_ATTEMPTS`] times before it counts, and a ByteStream read cut
//! off midway resumes at the offset it reached.

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use rbe_core::grpc_credentials::{with_tls, AuthChannel, BearerAuth};
use std::path::PathBuf;
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tonic::{Code, Status, Streaming};
use tracing::{debug, error, info, trace, warn};
use uuid::Uuid;

use crate::cas::{CasBackend, CasError, CasResult};
use rbe_core::types::DigestInfo;
use rbe_proto::build::bazel::remote::execution::v2::batch_update_blobs_request::Request as UpdateBlobRequest;
use rbe_proto::build::bazel::remote::execution::v2::content_addressable_storage_client::ContentAddressableStorageClient;
use rbe_proto::build::bazel::remote::execution::v2::{
    BatchReadBlobsRequest, BatchUpdateBlobsRequest, Digest, FindMissingBlobsRequest,
};
use rbe_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use rbe_proto::google::bytestream::{ReadRequest, ReadResponse, WriteRequest};

/// `DigestFunction.Value.SHA256` in the REAPI.
const SHA256_DIGEST_FUNCTION: i32 = 1;

/// Connection attempts made by [`GrpcCasBackend::new`] before giving up.
const CONNECT_ATTEMPTS: u32 = 30;
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Environment variable overriding the gRPC message size limit, in bytes.
const ENV_MAX_GRPC_MSG_SIZE: &str = "FERRIS_MAX_GRPC_MSG_SIZE";
const DEFAULT_MAX_GRPC_MSG_SIZE: usize = 100 * 1024 * 1024;

/// Largest blob that [`CasBackend::read_stream`] fetches with a unary batch
/// read when the ByteStream read cannot be started.
const UNARY_READ_FALLBACK_LIMIT: i64 = 4 * 1024 * 1024;

/// Depth of the channel feeding a ByteStream upload.
const UPLOAD_CHANNEL_DEPTH: usize = 64;

/// Environment variable overriding [`DEFAULT_MAX_IN_FLIGHT`].
const ENV_MAX_IN_FLIGHT: &str = "FERRIS_CAS_MAX_IN_FLIGHT";

/// Requests one connection carries at once. Each unary request is a small
/// DATA frame the server holds until it reads it, and h2 closes the
/// connection with `ENHANCE_YOUR_CALM` past a budget of them; a worker that
/// starts with a full queue would otherwise send hundreds at once.
const DEFAULT_MAX_IN_FLIGHT: usize = 64;

/// Attempts of an idempotent call that fails with a transport error.
const READ_ATTEMPTS: u32 = 4;

/// Wait before the first retry; it doubles with each further one.
const READ_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// Whether `status` is a transport failure rather than an answer: the
/// connection was refused, reset or closed (tonic reports these as
/// `Unavailable` or `Unknown`), or the server shed it with `ENHANCE_YOUR_CALM`
/// (`ResourceExhausted`).
fn is_transient(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Unavailable | Code::Unknown | Code::ResourceExhausted | Code::Aborted
    )
}

/// Runs `call` until it succeeds, fails with a status that is not
/// [`is_transient`], or has run [`READ_ATTEMPTS`] times.
async fn retry_transient<T, F, Fut>(what: &str, mut call: F) -> Result<T, Status>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Status>>,
{
    let mut backoff = READ_RETRY_BACKOFF;
    let mut attempt = 1;
    loop {
        match call().await {
            Err(status) if is_transient(&status) && attempt < READ_ATTEMPTS => {
                warn!(
                    "{what} failed ({}), retrying (attempt {}/{READ_ATTEMPTS})",
                    status.message(),
                    attempt + 1
                );
                tokio::time::sleep(backoff).await;
                backoff *= 2;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// The chunks of a ByteStream read that started as `first`. A transient
/// failure midway reopens the read at the offset reached, within the same
/// [`READ_ATTEMPTS`] budget.
fn resumable_read(
    client: ByteStreamClient<AuthChannel>,
    mut request: ReadRequest,
    first: Streaming<ReadResponse>,
) -> BoxStream<'static, CasResult<Bytes>> {
    Box::pin(async_stream::stream! {
        let mut inner = first;
        let mut resumes = 0;
        let limited = request.read_limit > 0;
        loop {
            match inner.message().await {
                Ok(Some(response)) => {
                    let data = Bytes::from(response.data);
                    request.read_offset += data.len() as i64;
                    if limited {
                        request.read_limit -= data.len() as i64;
                    }
                    yield Ok(data);
                }
                Ok(None) => break,
                Err(_) if limited && request.read_limit <= 0 => break,
                Err(status) if is_transient(&status) && resumes + 1 < READ_ATTEMPTS => {
                    resumes += 1;
                    warn!(
                        "ByteStream read of {} cut off at offset {} ({}), resuming",
                        request.resource_name,
                        request.read_offset,
                        status.message()
                    );
                    tokio::time::sleep(READ_RETRY_BACKOFF * (1 << resumes)).await;
                    let reopened = retry_transient("ByteStream read", || {
                        let mut client = client.clone();
                        let request = request.clone();
                        async move { client.read(request).await }
                    })
                    .await;
                    match reopened {
                        Ok(response) => inner = response.into_inner(),
                        Err(status) => {
                            yield Err(CasError::Storage(format!("ByteStream read error: {status}")));
                            break;
                        }
                    }
                }
                Err(status) => {
                    yield Err(CasError::Storage(format!("ByteStream read error: {status}")));
                    break;
                }
            }
        }
    })
}

/// CAS client for a remote REAPI endpoint.
pub struct GrpcCasBackend {
    client: ContentAddressableStorageClient<AuthChannel>,
    byte_stream_client: ByteStreamClient<AuthChannel>,
    instance_name: String,
}

fn proto_digest(digest: &DigestInfo) -> Digest {
    Digest {
        hash: digest.hash_to_string(),
        size_bytes: digest.size,
    }
}

fn digest_from_proto(digest: Digest) -> CasResult<DigestInfo> {
    DigestInfo::new(&digest.hash, digest.size_bytes)
        .map_err(|e| CasError::Storage(format!("Invalid digest: {}", e)))
}

/// The digest a batch response entry refers to; `operation` names the batch
/// in the error for a response that omits it.
fn response_digest(digest: Option<Digest>, operation: &str) -> CasResult<DigestInfo> {
    digest
        .map(digest_from_proto)
        .transpose()?
        .ok_or_else(|| CasError::Storage(format!("Missing digest in batch {operation} response")))
}

impl GrpcCasBackend {
    /// Connects to `endpoint` (`host:port`, or a full `http(s)://` URL),
    /// retrying every two seconds for up to a minute so the backend can start
    /// alongside a CAS that is still coming up. Every request carries the
    /// credentials of `auth`.
    ///
    /// Message sizes are limited to [`ENV_MAX_GRPC_MSG_SIZE`] bytes, 100 MiB
    /// by default, and requests in flight to [`ENV_MAX_IN_FLIGHT`], 64 by
    /// default.
    pub async fn new(endpoint: &str, auth: BearerAuth) -> CasResult<Self> {
        let url = if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
            endpoint.to_string()
        } else {
            format!("http://{}", endpoint)
        };
        let max_msg_size =
            rbe_core::env::parsed_or(ENV_MAX_GRPC_MSG_SIZE, DEFAULT_MAX_GRPC_MSG_SIZE);
        let max_in_flight = rbe_core::env::parsed(ENV_MAX_IN_FLIGHT)
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_IN_FLIGHT);

        let mut last_error = None;
        for attempt in 1..=CONNECT_ATTEMPTS {
            let target = Channel::from_shared(url.clone())
                .map_err(|e| CasError::Storage(format!("Invalid endpoint: {}", e)))?
                .concurrency_limit(max_in_flight);
            let connection = with_tls(target)
                .map_err(|e| CasError::Storage(format!("Invalid TLS configuration: {}", e)))?
                .connect()
                .await;
            match connection {
                Ok(channel) => {
                    info!(
                        "Connected to gRPC CAS backend at: {} (attempt {})",
                        endpoint, attempt
                    );
                    return Ok(Self {
                        client: ContentAddressableStorageClient::with_interceptor(
                            channel.clone(),
                            auth.clone(),
                        )
                        .max_decoding_message_size(max_msg_size)
                        .max_encoding_message_size(max_msg_size),
                        byte_stream_client: ByteStreamClient::with_interceptor(channel, auth)
                            .max_decoding_message_size(max_msg_size)
                            .max_encoding_message_size(max_msg_size),
                        instance_name: String::new(),
                    });
                }
                Err(e) => {
                    last_error = Some(e);
                    if attempt < CONNECT_ATTEMPTS {
                        info!(
                            "Waiting for CAS at {} (attempt {}/{})...",
                            endpoint, attempt, CONNECT_ATTEMPTS
                        );
                        tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                    }
                }
            }
        }

        Err(CasError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!(
                "Failed to connect to CAS at {} after {} attempts: {:?}",
                endpoint, CONNECT_ATTEMPTS, last_error
            ),
        )))
    }

    fn find_missing_request(&self, digests: &[DigestInfo]) -> FindMissingBlobsRequest {
        FindMissingBlobsRequest {
            instance_name: self.instance_name.clone(),
            blob_digests: digests.iter().map(proto_digest).collect(),
            digest_function: SHA256_DIGEST_FUNCTION,
        }
    }

    fn batch_read_request(&self, digests: &[DigestInfo]) -> BatchReadBlobsRequest {
        BatchReadBlobsRequest {
            instance_name: self.instance_name.clone(),
            digests: digests.iter().map(proto_digest).collect(),
            acceptable_compressors: vec![],
            digest_function: SHA256_DIGEST_FUNCTION,
        }
    }

    fn batch_update_request<'a>(
        &self,
        items: impl Iterator<Item = (&'a DigestInfo, &'a Bytes)>,
    ) -> BatchUpdateBlobsRequest {
        BatchUpdateBlobsRequest {
            instance_name: self.instance_name.clone(),
            requests: items
                .map(|(digest, data)| UpdateBlobRequest {
                    digest: Some(proto_digest(digest)),
                    data: data.to_vec(),
                    compressor: 0,
                })
                .collect(),
            digest_function: SHA256_DIGEST_FUNCTION,
        }
    }
}

/// The start of a ByteStream resource name: `<instance>/`, or nothing for
/// the default instance, which REAPI names without a leading slash.
fn instance_prefix(instance_name: &str) -> String {
    if instance_name.is_empty() {
        String::new()
    } else {
        format!("{instance_name}/")
    }
}

/// Feeds `stream` into a ByteStream write as `WriteRequest`s. The resource
/// name travels only on the first request, as the ByteStream protocol
/// requires; the last request carries `finish_write`.
async fn feed_upload(
    resource_name: String,
    mut stream: BoxStream<'static, CasResult<Bytes>>,
    tx: tokio::sync::mpsc::Sender<WriteRequest>,
) -> CasResult<()> {
    let mut offset = 0i64;
    let mut resource_name = Some(resource_name);

    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.inspect_err(|e| {
            error!("Error reading local stream for CAS upload: {}", e);
        })?;
        let chunk_len = chunk.len() as i64;
        let request = WriteRequest {
            resource_name: resource_name.take().unwrap_or_default(),
            write_offset: offset,
            finish_write: false,
            data: chunk.to_vec(),
        };
        if tx.send(request).await.is_err() {
            error!("ByteStream receiver dropped");
            return Err(CasError::Storage("ByteStream receiver dropped".to_string()));
        }
        offset += chunk_len;
    }

    let final_request = WriteRequest {
        resource_name: resource_name.unwrap_or_default(),
        write_offset: offset,
        finish_write: true,
        data: vec![],
    };
    let _ = tx.send(final_request).await;
    Ok(())
}

#[async_trait]
impl CasBackend for GrpcCasBackend {
    /// A failed RPC is logged and reported as not present.
    async fn contains(&self, digest: &DigestInfo) -> CasResult<bool> {
        trace!(
            "GrpcCasBackend::contains() called for digest: {} (size={})",
            digest.hash_to_string(),
            digest.size
        );

        let request = self.find_missing_request(std::slice::from_ref(digest));
        let response = retry_transient("FindMissingBlobs", || {
            let mut client = self.client.clone();
            let request = request.clone();
            async move { client.find_missing_blobs(request).await }
        })
        .await;
        match response {
            Ok(response) => Ok(response.into_inner().missing_blob_digests.is_empty()),
            Err(e) => {
                warn!("Failed to check blob existence: {}", e);
                Ok(false)
            }
        }
    }

    /// A failed RPC is logged and every digest is reported missing, so the
    /// caller uploads them again rather than trusting an unknown state.
    async fn find_missing(&self, digests: &[DigestInfo]) -> CasResult<Vec<DigestInfo>> {
        trace!(
            "GrpcCasBackend::find_missing() called for {} digests",
            digests.len()
        );

        if digests.is_empty() {
            return Ok(Vec::new());
        }

        let request = self.find_missing_request(digests);
        let response = retry_transient("FindMissingBlobs", || {
            let mut client = self.client.clone();
            let request = request.clone();
            async move { client.find_missing_blobs(request).await }
        })
        .await;
        match response {
            Ok(response) => response
                .into_inner()
                .missing_blob_digests
                .into_iter()
                .map(digest_from_proto)
                .collect(),
            Err(e) => {
                warn!("Failed to find missing blobs: {}", e);
                Ok(digests.to_vec())
            }
        }
    }

    /// A failed RPC or a non-OK status for the blob is reported as not
    /// present.
    async fn read(&self, digest: &DigestInfo) -> CasResult<Option<Bytes>> {
        trace!(
            "GrpcCasBackend::read() called for digest: {} (size={})",
            digest.hash_to_string(),
            digest.size
        );

        let request = self.batch_read_request(std::slice::from_ref(digest));
        let response = retry_transient("BatchReadBlobs", || {
            let mut client = self.client.clone();
            let request = request.clone();
            async move { client.batch_read_blobs(request).await }
        })
        .await;
        match response {
            Ok(response) => Ok(response
                .into_inner()
                .responses
                .into_iter()
                .next()
                .filter(|response| response.status.as_ref().map(|s| s.code).unwrap_or(0) == 0)
                .map(|response| response.data.into())),
            Err(e) => {
                warn!("Failed to read blob {}: {}", digest.hash_to_string(), e);
                Ok(None)
            }
        }
    }

    /// Blobs the remote reports with a non-OK status come back as `None`; a
    /// failed RPC fails the whole batch.
    async fn batch_read(
        &self,
        digests: &[DigestInfo],
    ) -> CasResult<Vec<(DigestInfo, Option<Bytes>)>> {
        trace!(
            "GrpcCasBackend::batch_read() called for {} digests",
            digests.len()
        );

        if digests.is_empty() {
            return Ok(Vec::new());
        }

        let request = self.batch_read_request(digests);
        let response = retry_transient("BatchReadBlobs", || {
            let mut client = self.client.clone();
            let request = request.clone();
            async move { client.batch_read_blobs(request).await }
        })
        .await;
        match response {
            Ok(response) => response
                .into_inner()
                .responses
                .into_iter()
                .map(|response| {
                    let digest = response_digest(response.digest, "read")?;
                    let ok = response.status.as_ref().map(|s| s.code).unwrap_or(0) == 0;
                    Ok((digest, ok.then(|| response.data.into())))
                })
                .collect(),
            Err(e) => {
                warn!("Failed to batch read {} blobs: {}", digests.len(), e);
                Err(CasError::Storage(format!("gRPC batch read failed: {}", e)))
            }
        }
    }

    /// Streams the blob over ByteStream, resuming at the offset reached when
    /// a transient failure cuts it off. When the stream cannot be started,
    /// blobs under 4 MiB are fetched with a unary read instead.
    async fn read_stream(
        &self,
        digest: &DigestInfo,
        offset: usize,
        limit: Option<usize>,
    ) -> CasResult<Option<BoxStream<'static, CasResult<Bytes>>>> {
        let request = ReadRequest {
            resource_name: format!(
                "{}blobs/{}/{}",
                instance_prefix(&self.instance_name),
                digest.hash_to_string(),
                digest.size
            ),
            read_offset: offset as i64,
            read_limit: limit.map(|l| l as i64).unwrap_or(0),
        };

        let response = retry_transient("ByteStream read", || {
            let mut client = self.byte_stream_client.clone();
            let request = request.clone();
            async move { client.read(request).await }
        })
        .await;
        match response {
            Ok(response) => Ok(Some(resumable_read(
                self.byte_stream_client.clone(),
                request,
                response.into_inner(),
            ))),
            Err(e) => {
                warn!(
                    "Failed to start ByteStream read for {}: {}",
                    digest.hash_to_string(),
                    e
                );
                if digest.size >= UNARY_READ_FALLBACK_LIMIT {
                    return Err(CasError::Storage(format!("ByteStream read failed: {}", e)));
                }
                Ok(self.read(digest).await?.map(|data| {
                    Box::pin(futures::stream::once(async move { Ok(data) }))
                        as BoxStream<'static, CasResult<Bytes>>
                }))
            }
        }
    }

    /// Uploads with a unary batch update. Only a failed RPC is an error; the
    /// per-blob status in the response is not inspected.
    /// A blob the remote rejects inside a successful `BatchUpdateBlobs`
    /// response fails the write: its status is per blob, not the RPC's.
    async fn write(&self, digest: &DigestInfo, data: Bytes) -> CasResult<()> {
        let mut results = self
            .batch_write(&[(*digest, data)])
            .await
            .inspect_err(|e| error!("Failed to write blob {}: {}", digest.hash_to_string(), e))?;
        match results.pop() {
            Some((_, result)) => result,
            None => Err(CasError::Storage(format!(
                "CAS answered nothing for blob {}",
                digest.hash_to_string()
            ))),
        }
    }

    /// Blobs the remote rejects come back with an error carrying its status;
    /// a failed RPC fails the whole batch.
    async fn batch_write(
        &self,
        items: &[(DigestInfo, Bytes)],
    ) -> CasResult<Vec<(DigestInfo, CasResult<()>)>> {
        trace!(
            "GrpcCasBackend::batch_write() called for {} blobs",
            items.len()
        );

        if items.is_empty() {
            return Ok(Vec::new());
        }

        let request = self.batch_update_request(items.iter().map(|(d, data)| (d, data)));
        match self.client.clone().batch_update_blobs(request).await {
            Ok(response) => response
                .into_inner()
                .responses
                .into_iter()
                .map(|response| {
                    let digest = response_digest(response.digest, "write")?;
                    let status_code = response.status.as_ref().map(|s| s.code).unwrap_or(0);
                    let result = if status_code == 0 {
                        Ok(())
                    } else {
                        let message = response
                            .status
                            .as_ref()
                            .map(|s| s.message.clone())
                            .unwrap_or_default();
                        Err(CasError::Storage(format!(
                            "CAS rejected blob: {} (code {})",
                            message, status_code
                        )))
                    };
                    Ok((digest, result))
                })
                .collect(),
            Err(e) => {
                error!("Failed to batch write {} blobs: {}", items.len(), e);
                Err(CasError::Storage(format!("gRPC batch write failed: {}", e)))
            }
        }
    }

    /// Uploads over ByteStream. The write succeeds only if the local stream
    /// was consumed without error and the remote committed exactly
    /// `digest.size` bytes.
    async fn write_stream(
        &self,
        digest: &DigestInfo,
        stream: BoxStream<'static, CasResult<Bytes>>,
    ) -> CasResult<()> {
        let resource_name = format!(
            "{}uploads/{}/blobs/{}/{}",
            instance_prefix(&self.instance_name),
            Uuid::new_v4(),
            digest.hash_to_string(),
            digest.size
        );

        let (tx, rx) = tokio::sync::mpsc::channel::<WriteRequest>(UPLOAD_CHANNEL_DEPTH);
        let feeder = tokio::spawn(feed_upload(resource_name, stream, tx));

        let response = match self
            .byte_stream_client
            .clone()
            .write(tonic::Request::new(ReceiverStream::new(rx)))
            .await
        {
            Ok(response) => response,
            Err(e) => {
                feeder.abort();
                return Err(CasError::Storage(format!(
                    "gRPC ByteStream write failed: {}",
                    e
                )));
            }
        };

        match feeder.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(CasError::Storage(format!(
                    "Local stream error during ByteStream upload: {}",
                    e
                )))
            }
            Err(e) => return Err(CasError::Storage(format!("Stream task failed: {}", e))),
        }

        let committed = response.into_inner().committed_size;
        if committed != digest.size {
            return Err(CasError::Storage(format!(
                "Partial ByteStream upload: expected {} bytes, committed {}",
                digest.size, committed
            )));
        }
        debug!(
            "ByteStream upload successful for {}",
            digest.hash_to_string()
        );
        Ok(())
    }

    /// The remote CAS manages its own retention; deletion is a no-op.
    async fn delete(&self, _digest: &DigestInfo) -> CasResult<()> {
        debug!("Delete not supported by gRPC CAS backend");
        Ok(())
    }

    async fn local_path(&self, _digest: &DigestInfo) -> CasResult<Option<PathBuf>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_instance_has_no_leading_slash() {
        assert_eq!(instance_prefix(""), "");
        assert_eq!(instance_prefix("main"), "main/");
    }

    use rbe_proto::build::bazel::remote::execution::v2::{
        batch_update_blobs_response,
        content_addressable_storage_server::{
            ContentAddressableStorage, ContentAddressableStorageServer,
        },
        BatchReadBlobsRequest, BatchReadBlobsResponse, BatchUpdateBlobsRequest,
        BatchUpdateBlobsResponse, FindMissingBlobsRequest, FindMissingBlobsResponse,
        GetTreeRequest, GetTreeResponse, SpliceBlobRequest, SpliceBlobResponse, SplitBlobRequest,
        SplitBlobResponse,
    };
    use rbe_proto::google::bytestream::byte_stream_server::{ByteStream, ByteStreamServer};
    use rbe_proto::google::bytestream::{
        QueryWriteStatusRequest, QueryWriteStatusResponse, WriteResponse,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tonic::{Request, Response};

    /// Serves `data` in chunks of `CHUNK` bytes from the requested offset,
    /// cutting the first `cuts` reads off with `Unavailable` after one chunk.
    struct FlakyByteStream {
        data: Vec<u8>,
        cuts: usize,
        offsets: Arc<parking_lot::Mutex<Vec<i64>>>,
        reads: AtomicUsize,
    }

    const CHUNK: usize = 1000;

    #[tonic::async_trait]
    impl ByteStream for FlakyByteStream {
        type ReadStream = ReceiverStream<Result<ReadResponse, Status>>;

        async fn read(
            &self,
            request: Request<ReadRequest>,
        ) -> Result<Response<Self::ReadStream>, Status> {
            let request = request.into_inner();
            self.offsets.lock().push(request.read_offset);
            let cut = self.reads.fetch_add(1, Ordering::SeqCst) < self.cuts;
            let start = request.read_offset as usize;
            let end = match request.read_limit {
                0 => self.data.len(),
                limit => (start + limit as usize).min(self.data.len()),
            };
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let chunks: Vec<Vec<u8>> = self.data[start..end]
                .chunks(CHUNK)
                .map(<[u8]>::to_vec)
                .collect();
            tokio::spawn(async move {
                for (i, data) in chunks.into_iter().enumerate() {
                    if cut && i == 1 {
                        let _ = tx.send(Err(Status::unavailable("connection reset"))).await;
                        return;
                    }
                    let _ = tx.send(Ok(ReadResponse { data })).await;
                }
            });
            Ok(Response::new(ReceiverStream::new(rx)))
        }

        async fn write(
            &self,
            _: Request<Streaming<WriteRequest>>,
        ) -> Result<Response<WriteResponse>, Status> {
            Err(Status::unimplemented("write"))
        }

        async fn query_write_status(
            &self,
            _: Request<QueryWriteStatusRequest>,
        ) -> Result<Response<QueryWriteStatusResponse>, Status> {
            Err(Status::unimplemented("query_write_status"))
        }
    }

    /// A [`GrpcCasBackend`] connected to a [`FlakyByteStream`] serving
    /// `data`, and the offsets of the reads it received.
    async fn flaky_backend(
        data: Vec<u8>,
        cuts: usize,
    ) -> (GrpcCasBackend, Arc<parking_lot::Mutex<Vec<i64>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let offsets = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let service = FlakyByteStream {
            data,
            cuts,
            offsets: offsets.clone(),
            reads: AtomicUsize::new(0),
        };
        let incoming =
            tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(ByteStreamServer::new(service))
                .serve_with_incoming(incoming),
        );
        let backend = GrpcCasBackend::new(&address.to_string(), BearerAuth::default())
            .await
            .unwrap();
        (backend, offsets)
    }

    async fn read_all(backend: &GrpcCasBackend, digest: &DigestInfo) -> CasResult<Vec<u8>> {
        let mut stream = backend.read_stream(digest, 0, None).await?.unwrap();
        let mut read = Vec::new();
        while let Some(chunk) = stream.next().await {
            read.extend_from_slice(&chunk?);
        }
        Ok(read)
    }

    fn sample(len: usize) -> (Vec<u8>, DigestInfo) {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data));
        let digest = DigestInfo::new(&hash, len as i64).unwrap();
        (data, digest)
    }

    /// A CAS that answers a blob that does not match its digest as
    /// FerrisRBE does: `INVALID_ARGUMENT` for that blob, in a batch that
    /// succeeds.
    struct VerifyingCas(Arc<dyn CasBackend>);

    #[tonic::async_trait]
    impl ContentAddressableStorage for VerifyingCas {
        type GetTreeStream = ReceiverStream<Result<GetTreeResponse, Status>>;

        async fn batch_update_blobs(
            &self,
            request: Request<BatchUpdateBlobsRequest>,
        ) -> Result<Response<BatchUpdateBlobsResponse>, Status> {
            let mut responses = Vec::new();
            for blob in request.into_inner().requests {
                let digest = blob.digest.unwrap();
                let wanted = DigestInfo::new(&digest.hash, digest.size_bytes).unwrap();
                let code = match self.0.write(&wanted, Bytes::from(blob.data)).await {
                    Ok(()) => tonic::Code::Ok,
                    Err(_) => tonic::Code::InvalidArgument,
                };
                responses.push(batch_update_blobs_response::Response {
                    digest: Some(digest),
                    status: Some(rbe_proto::google::rpc::Status {
                        code: code as i32,
                        ..Default::default()
                    }),
                });
            }
            Ok(Response::new(BatchUpdateBlobsResponse { responses }))
        }

        async fn find_missing_blobs(
            &self,
            _: Request<FindMissingBlobsRequest>,
        ) -> Result<Response<FindMissingBlobsResponse>, Status> {
            Err(Status::unimplemented("find_missing_blobs"))
        }

        async fn batch_read_blobs(
            &self,
            _: Request<BatchReadBlobsRequest>,
        ) -> Result<Response<BatchReadBlobsResponse>, Status> {
            Err(Status::unimplemented("batch_read_blobs"))
        }

        async fn get_tree(
            &self,
            _: Request<GetTreeRequest>,
        ) -> Result<Response<Self::GetTreeStream>, Status> {
            Err(Status::unimplemented("get_tree"))
        }

        async fn split_blob(
            &self,
            _: Request<SplitBlobRequest>,
        ) -> Result<Response<SplitBlobResponse>, Status> {
            Err(Status::unimplemented("split_blob"))
        }

        async fn splice_blob(
            &self,
            _: Request<SpliceBlobRequest>,
        ) -> Result<Response<SpliceBlobResponse>, Status> {
            Err(Status::unimplemented("splice_blob"))
        }
    }

    #[tokio::test]
    async fn a_blob_the_server_rejects_inside_a_successful_batch_fails_the_write() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let store: Arc<dyn crate::cas::CasBackend> =
            Arc::new(crate::cas::backends::ObjectStoreBackend::new(
                Arc::new(object_store::memory::InMemory::new()),
                "",
            ));
        let service = ContentAddressableStorageServer::new(VerifyingCas(store.clone()));
        let incoming =
            tonic::transport::server::TcpIncoming::from_listener(listener, true, None).unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(incoming),
        );
        let backend = GrpcCasBackend::new(&address.to_string(), BearerAuth::default())
            .await
            .unwrap();
        let (data, digest) = sample(64);

        let mut corrupted = data.clone();
        corrupted[0] ^= 0xff;
        let rejected = backend.write(&digest, Bytes::from(corrupted)).await;
        assert!(
            matches!(&rejected, Err(CasError::Storage(m)) if m.contains("CAS rejected blob")),
            "{rejected:?}"
        );
        assert!(!store.contains(&digest).await.unwrap());

        backend.write(&digest, Bytes::from(data)).await.unwrap();
        assert!(store.contains(&digest).await.unwrap());
    }

    #[tokio::test]
    async fn a_read_cut_off_midway_resumes_where_it_stopped() {
        let (data, digest) = sample(5 * CHUNK);
        let (backend, offsets) = flaky_backend(data.clone(), 2).await;

        assert_eq!(read_all(&backend, &digest).await.unwrap(), data);
        assert_eq!(*offsets.lock(), vec![0, CHUNK as i64, 2 * CHUNK as i64]);
    }

    #[tokio::test]
    async fn a_read_that_keeps_getting_cut_off_fails_after_its_attempts() {
        let (data, digest) = sample(5 * CHUNK);
        let (backend, offsets) = flaky_backend(data, usize::MAX).await;

        let error = read_all(&backend, &digest).await.unwrap_err();
        assert!(error.to_string().contains("connection reset"), "{error}");
        assert_eq!(offsets.lock().len(), READ_ATTEMPTS as usize);
    }
}
