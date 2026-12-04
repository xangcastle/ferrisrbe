//! `ferris-runner image`: an ext4 volume kept in the CAS as a block image, so a
//! node that has never run Bazel gets a warm volume whole: the inodes and
//! ctimes Bazel compares come back as they were, and a server restored over
//! it reloads nothing (docs/ephemeral-runners.md).
//!
//! `push` cuts the volume, or a sparse image file of one, into chunks at
//! fixed offsets, compresses each one that holds data and stores it in the
//! CAS unless it is already there, so a generation uploads only what changed
//! since the last. The manifest is recorded in the Action Cache under the
//! name, which keeps it within the caller's tenant. With `FERRIS_API_URL` the
//! chunks go straight to the CAS tier on S3 (`PUT /api/cas/blobs`), which is
//! where jobs read them, not through the server's disk; and the manifest is
//! recorded only once S3 holds every chunk it names, inherited ones too, so
//! a chunk the bucket's lifecycle expired is uploaded again instead of
//! leaving an image no job can pull.
//!
//! `pull` rebuilds the image as a sparse file. With `FERRIS_API_URL` it reads
//! the chunks straight from S3 through URLs the server signs, so a node
//! does not share the server's bandwidth with every build; a chunk without
//! one comes over ByteStream. It leaves the manifest beside the image
//! ([`manifest_path`]), and given an earlier image with its manifest as the
//! base, takes the chunks the two share from it instead of fetching them: a
//! producer round rewrites about a quarter of them. On a file system with
//! reflinks (XFS, as CI nodes have) those chunks are cloned, not copied: the
//! two generations share their blocks on the node's disk.
//!
//! `push --base` takes such a clone: a chunk whose blocks are still the
//! base's, at the same offsets, has the base's bytes, since a file system
//! never rewrites a shared block in place. Its hash comes from the base's
//! manifest, without reading or compressing it, nor asking the CAS whether
//! it holds it; only the chunks a job wrote are packed and uploaded.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures::{stream, StreamExt, TryStreamExt};
use rbe_core::types::DigestInfo;
use rbe_storage::cas::CasBackend;
use serde::{Deserialize, Serialize};

use super::{flag, metadata, positional, retrying, Chunk, Remote, ZSTD_LEVEL};

use rbe_core::warm_protocol::IMAGE_MANIFEST_VERSION;
const IMAGE_CHUNK_BYTES: u64 = 64 << 20;
const PARALLEL_CHUNKS: usize = 8;
const DEFAULT_PULL_JOBS: usize = 16;
const URLS_PER_REQUEST: usize = 1000;
/// How long a node waits for S3 to answer a connection before it takes a
/// chunk from the server: without a limit a node that cannot reach the
/// bucket waited for the kernel to give up on each connection, 98 s against
/// 22 s for an image of 36 chunks.
const S3_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a chunk's download may go without receiving anything.
const S3_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Unit `pull` checks for zeros before writing, so the image stays sparse.
const ZERO_RUN: usize = 1 << 20;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct ImageManifest {
    version: u32,
    name: String,
    created_at: String,
    size: u64,
    chunk_bytes: u64,
    chunks: Vec<ImageChunk>,
    metadata: BTreeMap<String, String>,
}

/// The chunk at `index * chunk_bytes`, compressed; chunks that are all
/// zeros are left out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct ImageChunk {
    index: u64,
    hash: String,
    size: i64,
}

impl ImageChunk {
    fn blob(&self) -> Chunk {
        Chunk {
            hash: self.hash.clone(),
            size: self.size,
        }
    }
}

fn image_key(name: &str) -> rbe_proto::build::bazel::remote::execution::v2::Digest {
    let key = rbe_core::warm_protocol::image_key(name);
    rbe_proto::build::bazel::remote::execution::v2::Digest {
        hash: key.hash_to_string(),
        size_bytes: key.size,
    }
}

#[cfg(target_os = "linux")]
/// The name that always points at the newest image of a warm profile, so a
/// producer with no state of its own finds where to start from.
pub(super) fn latest_name(profile: &str) -> String {
    format!("warm/{profile}/latest")
}

pub(super) async fn run(args: &[String]) -> Result<()> {
    let rest = args.get(1..).unwrap_or_default();
    let name = flag(rest, "--name").context("--name is required")?;
    let paths = positional(rest);
    let [path] = paths.as_slice() else {
        bail!(
            "ferris-runner image {} takes one path",
            args.first().map_or("", String::as_str)
        );
    };
    let remote = Remote::connect().await?;
    match args.first().map(String::as_str) {
        Some("push") => {
            let scratch = flag(rest, "--scratch").map_or_else(std::env::temp_dir, PathBuf::from);
            let aliases: Vec<String> = flag(rest, "--alias").into_iter().collect();
            let base = flag(rest, "--base").map(PathBuf::from);
            push(
                &remote,
                &name,
                &aliases,
                Path::new(path),
                &scratch,
                metadata(rest)?,
                base.as_deref(),
            )
            .await
            .map(|_| ())
        }
        Some("pull") => {
            let jobs = flag(rest, "--jobs")
                .map(|jobs| jobs.parse())
                .transpose()
                .context("--jobs takes a number")?
                .unwrap_or(DEFAULT_PULL_JOBS);
            let base = flag(rest, "--base").map(PathBuf::from);
            let manifest = pull(&remote, &name, Path::new(path), jobs, base.as_deref()).await?;
            println!("{}", serde_json::to_string(&manifest.metadata)?);
            Ok(())
        }
        _ => bail!("ferris-runner image takes push or pull"),
    }
}

/// Removes the file when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The indexes of the chunks of `file` that hold data, found by skipping
/// its holes instead of reading them.
fn data_chunks(file: &File, size: u64, chunk: u64) -> Result<Vec<u64>> {
    let fd = file.as_raw_fd();
    let mut indexes = Vec::new();
    let mut offset = 0u64;
    while offset < size {
        let start = unsafe { libc::lseek(fd, offset as libc::off_t, libc::SEEK_DATA) };
        if start < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(error).context("looking for data in the image");
        }
        let end = unsafe { libc::lseek(fd, start, libc::SEEK_HOLE) };
        if end < 0 {
            return Err(std::io::Error::last_os_error()).context("looking for holes in the image");
        }
        let (first, last) = (start as u64 / chunk, (end as u64 - 1) / chunk);
        if indexes.last() != Some(&first) {
            indexes.push(first);
        }
        indexes.extend(first + 1..=last);
        offset = (last + 1) * chunk;
    }
    Ok(indexes)
}

/// The chunk at `index`, compressed, or `None` when it is all zeros.
fn pack_chunk(file: &File, index: u64, chunk: u64, size: u64) -> Result<Option<Bytes>> {
    let len = chunk.min(size - index * chunk) as usize;
    let mut data = vec![0u8; len];
    file.read_exact_at(&mut data, index * chunk)?;
    if data.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    Ok(Some(Bytes::from(zstd::bulk::compress(&data, ZSTD_LEVEL)?)))
}

/// What a push uploaded, for the round's report.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PushReport {
    pub chunks: u64,
    pub uploaded_chunks: u64,
    pub uploaded_bytes: u64,
}

async fn push(
    remote: &Remote,
    name: &str,
    aliases: &[String],
    source: &Path,
    scratch: &Path,
    metadata: BTreeMap<String, String>,
    base: Option<&Path>,
) -> Result<PushReport> {
    let started = Instant::now();
    let (image, device_copy) = if std::fs::metadata(source)?.file_type().is_block_device() {
        let raw = scratch.join(format!("image-{}.raw", std::process::id()));
        let _ = std::fs::remove_file(&raw);
        let guard = Scratch(raw.clone());
        let status = std::process::Command::new("e2image")
            .arg("-ra")
            .arg(source)
            .arg(&raw)
            .status()
            .context("running e2image")?;
        if !status.success() {
            bail!("e2image of {} failed with {status}", source.display());
        }
        (raw, Some(guard))
    } else {
        (source.to_path_buf(), None)
    };
    let file = Arc::new(File::open(&image)?);
    let size = file.metadata()?.len();
    let indexes = data_chunks(&file, size, IMAGE_CHUNK_BYTES)?;
    let inherited = match base {
        Some(base) if device_copy.is_none() => inherited_chunks(&file, base, size)?,
        _ => HashMap::new(),
    };
    let uploaded = AtomicU64::new(0);
    let uploaded_bytes = AtomicU64::new(0);
    let store = ServerChunks {
        remote,
        client: reqwest::Client::new(),
    };
    let mut chunks: Vec<ImageChunk> = stream::iter(indexes)
        .map(|index| {
            let (file, uploaded, uploaded_bytes) = (file.clone(), &uploaded, &uploaded_bytes);
            let store = &store;
            let inherited = inherited.get(&index).cloned();
            async move {
                if inherited.is_some() {
                    return anyhow::Ok(inherited);
                }
                let packed = tokio::task::spawn_blocking(move || {
                    pack_chunk(&file, index, IMAGE_CHUNK_BYTES, size)
                })
                .await??;
                let Some(data) = packed else {
                    return Ok(None);
                };
                let digest = DigestInfo::from_bytes(&data);
                let size = data.len() as u64;
                let stored = match store_chunk(store, digest, data.clone()).await? {
                    Some(uploaded) => uploaded,
                    None if remote.cas.find_missing(&[digest]).await?.is_empty() => false,
                    None => {
                        remote.put(data).await?;
                        true
                    }
                };
                if stored {
                    uploaded.fetch_add(1, Ordering::Relaxed);
                    uploaded_bytes.fetch_add(size, Ordering::Relaxed);
                }
                anyhow::Ok(Some(ImageChunk {
                    index,
                    hash: digest.hash_to_string(),
                    size: digest.size,
                }))
            }
        })
        .buffered(PARALLEL_CHUNKS)
        .try_filter_map(|chunk| async move { Ok(chunk) })
        .try_collect()
        .await?;
    let restored = complete_on_s3(&store, &file, size, IMAGE_CHUNK_BYTES, &mut chunks).await?;
    let manifest = ImageManifest {
        version: IMAGE_MANIFEST_VERSION,
        name: name.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        size,
        chunk_bytes: IMAGE_CHUNK_BYTES,
        chunks,
        metadata,
    };
    let recorded = Bytes::from(serde_json::to_vec(&manifest)?);
    remote.record(image_key(name), recorded.clone()).await?;
    for alias in aliases {
        remote.record(image_key(alias), recorded.clone()).await?;
    }
    let stored: i64 = manifest.chunks.iter().map(|c| c.size).sum();
    let report = PushReport {
        chunks: manifest.chunks.len() as u64,
        uploaded_chunks: uploaded.into_inner(),
        uploaded_bytes: uploaded_bytes.into_inner(),
    };
    eprintln!(
        "pushed image {name}: {} chunks, {} MB compressed, {} inherited from the base; uploaded {} new chunks, {} MB, and {restored} S3 had lost, in {:.1} s",
        report.chunks,
        stored >> 20,
        inherited.len(),
        report.uploaded_chunks,
        report.uploaded_bytes >> 20,
        started.elapsed().as_secs_f64()
    );
    Ok(report)
}

#[derive(Serialize)]
struct BlobRef<'a> {
    hash: &'a str,
    size_bytes: i64,
}

#[derive(Deserialize)]
struct BlobUrl {
    hash: String,
    url: Option<String>,
}

#[derive(Deserialize)]
struct BlobUrls {
    urls: Vec<BlobUrl>,
}

/// The CAS tier on S3 as a push sees it: which chunks it lacks, and putting
/// one there.
trait ChunkStore {
    /// The hashes of `chunks` S3 lacks; `None` when it cannot tell.
    async fn missing(&self, chunks: &[ImageChunk]) -> Result<Option<HashSet<String>>>;
    /// Puts the chunk `data` on S3.
    async fn upload(&self, digest: DigestInfo, data: Bytes) -> Result<()>;
}

/// [`ChunkStore`] through the server: `POST /api/cas/urls` to ask S3 and
/// `PUT /api/cas/blobs` to upload, not the CAS, whose answer may come from
/// the server's disk while the bucket already expired the chunk. Without an
/// API, or against a server that predates the upload endpoint, it falls
/// back to the CAS.
struct ServerChunks<'a> {
    remote: &'a Remote,
    client: reqwest::Client,
}

impl ChunkStore for ServerChunks<'_> {
    async fn missing(&self, chunks: &[ImageChunk]) -> Result<Option<HashSet<String>>> {
        let Some(api) = &self.remote.api_url else {
            return Ok(None);
        };
        let mut missing = HashSet::new();
        for batch in chunks.chunks(URLS_PER_REQUEST) {
            let body = serde_json::json!({
                "digests": batch
                    .iter()
                    .map(|c| BlobRef { hash: &c.hash, size_bytes: c.size })
                    .collect::<Vec<_>>()
            })
            .to_string();
            let answer = retrying("asking S3 for the chunks", || {
                let mut request = self
                    .client
                    .post(format!("{api}/api/cas/urls"))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.clone());
                if let Some(token) = &self.remote.token {
                    request = request.bearer_auth(token);
                }
                async move {
                    let response = request.send().await?;
                    if response.status() == reqwest::StatusCode::NOT_IMPLEMENTED {
                        return Ok(None);
                    }
                    let body = response.error_for_status()?.bytes().await?;
                    Ok(Some(serde_json::from_slice::<BlobUrls>(&body)?))
                }
            })
            .await?;
            let Some(answer) = answer else {
                return Ok(None);
            };
            missing.extend(
                answer
                    .urls
                    .into_iter()
                    .filter(|u| u.url.is_none())
                    .map(|u| u.hash),
            );
        }
        Ok(Some(missing))
    }

    async fn upload(&self, digest: DigestInfo, data: Bytes) -> Result<()> {
        let Some(api) = &self.remote.api_url else {
            self.remote.put(data).await?;
            return Ok(());
        };
        let url = format!(
            "{api}/api/cas/blobs/{}/{}",
            digest.hash_to_string(),
            digest.size
        );
        let unsupported = retrying("uploading a chunk to S3", || {
            let mut request = self.client.put(&url).body(data.clone());
            if let Some(token) = &self.remote.token {
                request = request.bearer_auth(token);
            }
            let url = &url;
            async move {
                let response = request.send().await?;
                let status = response.status();
                if status.is_success() {
                    return Ok(false);
                }
                if matches!(
                    status,
                    reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::METHOD_NOT_ALLOWED
                        | reqwest::StatusCode::NOT_IMPLEMENTED
                ) {
                    return Ok(true);
                }
                bail!(
                    "PUT {url}: {status} {}",
                    response.text().await.unwrap_or_default()
                )
            }
        })
        .await?;
        if unsupported {
            self.remote.put(data).await?;
        }
        Ok(())
    }
}

/// Stores the chunk `data` unless S3 already holds it, and says whether it
/// uploaded it; `None`, storing nothing, when `store` cannot tell.
async fn store_chunk(
    store: &impl ChunkStore,
    digest: DigestInfo,
    data: Bytes,
) -> Result<Option<bool>> {
    let chunk = ImageChunk {
        index: 0,
        hash: digest.hash_to_string(),
        size: digest.size,
    };
    match store.missing(std::slice::from_ref(&chunk)).await? {
        Some(missing) if missing.is_empty() => Ok(Some(false)),
        Some(_) => {
            store.upload(digest, data).await?;
            Ok(Some(true))
        }
        None => Ok(None),
    }
}

/// Uploads again every chunk of `chunks` S3 lacks, packed from `file` (an
/// inherited chunk's bytes are still there, at its offset), so the image is
/// whole on S3 before its manifest names it. A chunk that now packs to
/// other bytes than the base recorded takes its new digest. Returns how
/// many it uploaded; fails if S3 still lacks any after that.
async fn complete_on_s3(
    store: &impl ChunkStore,
    file: &Arc<File>,
    size: u64,
    chunk_bytes: u64,
    chunks: &mut [ImageChunk],
) -> Result<u64> {
    let Some(missing) = store.missing(chunks).await? else {
        return Ok(0);
    };
    if missing.is_empty() {
        return Ok(0);
    }
    let lost: Vec<(usize, u64)> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| missing.contains(&c.hash))
        .map(|(i, c)| (i, c.index))
        .collect();
    let repacked: Vec<(usize, ImageChunk)> = stream::iter(lost)
        .map(|(i, index)| {
            let file = file.clone();
            async move {
                let packed = tokio::task::spawn_blocking(move || {
                    pack_chunk(&file, index, chunk_bytes, size)
                })
                .await??
                .with_context(|| format!("chunk {index} is all zeros but the image names it"))?;
                let digest = DigestInfo::from_bytes(&packed);
                store.upload(digest, packed).await?;
                anyhow::Ok((
                    i,
                    ImageChunk {
                        index,
                        hash: digest.hash_to_string(),
                        size: digest.size,
                    },
                ))
            }
        })
        .buffered(PARALLEL_CHUNKS)
        .try_collect()
        .await?;
    let restored = repacked.len() as u64;
    for (i, chunk) in repacked {
        if let Some(slot) = chunks.get_mut(i) {
            *slot = chunk;
        }
    }
    if let Some(still) = store.missing(chunks).await? {
        if !still.is_empty() {
            bail!("S3 still lacks {} chunks after uploading them", still.len());
        }
    }
    Ok(restored)
}

/// Signed S3 URLs of the chunks from `POST /api/cas/urls`; empty when the
/// server has no API URL configured or cannot sign.
async fn signed_urls(
    remote: &Remote,
    client: &reqwest::Client,
    chunks: &[ImageChunk],
) -> HashMap<String, String> {
    let Some(api) = &remote.api_url else {
        return HashMap::new();
    };
    let mut urls = HashMap::new();
    for batch in chunks.chunks(URLS_PER_REQUEST) {
        let body = serde_json::json!({
            "digests": batch
                .iter()
                .map(|c| BlobRef { hash: &c.hash, size_bytes: c.size })
                .collect::<Vec<_>>()
        });
        let mut request = client
            .post(format!("{api}/api/cas/urls"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        if let Some(token) = &remote.token {
            request = request.bearer_auth(token);
        }
        let answer = match request.send().await.and_then(|r| r.error_for_status()) {
            Ok(response) => match response.bytes().await {
                Ok(body) => serde_json::from_slice::<BlobUrls>(&body).map_err(anyhow::Error::from),
                Err(e) => Err(e.into()),
            },
            Err(e) => Err(e.into()),
        };
        match answer {
            Ok(answer) => urls.extend(
                answer
                    .urls
                    .into_iter()
                    .filter_map(|u| u.url.map(|url| (u.hash, url))),
            ),
            Err(e) => {
                eprintln!("no signed URLs from {api}, reading the chunks over ByteStream: {e}");
                return HashMap::new();
            }
        }
    }
    urls
}

/// The compressed chunk, from its signed URL when it has one and over
/// ByteStream otherwise or when the URL fails; either way checked against
/// its digest.
async fn fetch_chunk(
    remote: &Remote,
    s3: &SignedChunks,
    url: Option<&String>,
    chunk: &ImageChunk,
) -> Result<Bytes> {
    let digest = chunk.blob().digest()?;
    if let Some(url) = url {
        if let Some(data) = s3.fetch(url, &chunk.hash, &digest).await {
            return Ok(data);
        }
    }
    remote.get(&chunk.blob()).await
}

/// The chunks of one pull read by their signed URLs. Once S3 does not
/// answer a connection or stops sending, the rest of the pull takes every
/// chunk from the server, so a node that cannot reach the bucket pays one
/// wait and not one per chunk.
struct SignedChunks {
    client: reqwest::Client,
    unreachable: AtomicBool,
    fallbacks: AtomicU64,
}

impl SignedChunks {
    fn new(connect: Duration, read: Duration) -> Result<Self> {
        Ok(Self {
            client: rbe_tls_roots::http_client_builder()
                .connect_timeout(connect)
                .read_timeout(read)
                .build()?,
            unreachable: AtomicBool::new(false),
            fallbacks: AtomicU64::new(0),
        })
    }

    /// The chunk at `url` when it comes whole with `digest`; `None`, and a
    /// fallback counted, otherwise.
    async fn fetch(&self, url: &str, hash: &str, digest: &DigestInfo) -> Option<Bytes> {
        if self.unreachable.load(Ordering::Relaxed) {
            self.fallbacks.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let fetched = match self
            .client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
        {
            Ok(response) => response.bytes().await,
            Err(e) => Err(e),
        };
        match fetched {
            Ok(data) if DigestInfo::from_bytes(&data) == *digest => return Some(data),
            Ok(_) => eprintln!("chunk {hash} came from S3 with other contents"),
            Err(e) if e.is_connect() || e.is_timeout() => {
                if !self.unreachable.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "S3 does not answer ({e:#}): the rest of the chunks come from the server"
                    );
                }
            }
            Err(e) => eprintln!("chunk {hash} not read from S3: {e:#}"),
        }
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
        None
    }
}

/// Puts in `target` the `len` bytes of `base` at `offset`, cloned when the
/// file system can share the blocks and copied otherwise; `true` when
/// cloned.
fn copy_from_base(base: &File, target: &File, offset: u64, len: u64) -> std::io::Result<bool> {
    if clone_range(base, target, offset, len)? {
        return Ok(true);
    }
    let mut raw = vec![0u8; len as usize];
    base.read_exact_at(&mut raw, offset)?;
    write_chunk(target, offset, &raw)?;
    Ok(false)
}

/// Makes `len` bytes of `target` at `offset` share the blocks of `base` at
/// the same offset (`FICLONERANGE`); `false` when the file system cannot,
/// or the range is not block-aligned short of the end of `base`.
#[cfg(target_os = "linux")]
fn clone_range(base: &File, target: &File, offset: u64, len: u64) -> std::io::Result<bool> {
    #[repr(C)]
    struct FileCloneRange {
        src_fd: i64,
        src_offset: u64,
        src_length: u64,
        dest_offset: u64,
    }
    const FICLONERANGE: u64 = 0x4020_940d;
    let range = FileCloneRange {
        src_fd: i64::from(base.as_raw_fd()),
        src_offset: offset,
        src_length: len,
        dest_offset: offset,
    };
    if unsafe { libc::ioctl(target.as_raw_fd(), FICLONERANGE as _, &range) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn clone_range(_: &File, _: &File, _: u64, _: u64) -> std::io::Result<bool> {
    Ok(false)
}

/// The chunks of the image `file` still made of the blocks the earlier
/// image `base` has at the same offsets, by index, as `base`'s manifest
/// names them. Empty when `base` has no manifest of this layout or the file
/// system does not map its files (FIEMAP).
fn inherited_chunks(file: &File, base: &Path, size: u64) -> Result<HashMap<u64, ImageChunk>> {
    let manifest: ImageManifest = match std::fs::read(manifest_path(base))
        .map_err(anyhow::Error::from)
        .and_then(|data| Ok(serde_json::from_slice(&data)?))
    {
        Ok(manifest) => manifest,
        Err(e) => {
            eprintln!("pushing without the base {}: {e:#}", base.display());
            return Ok(HashMap::new());
        }
    };
    if manifest.size != size || manifest.chunk_bytes != IMAGE_CHUNK_BYTES {
        eprintln!(
            "pushing without the base {}: another layout",
            base.display()
        );
        return Ok(HashMap::new());
    }
    let (Some(ours), Some(theirs)) = (extents(file)?, extents(&File::open(base)?)?) else {
        eprintln!(
            "pushing without the base {}: the file system maps no extents",
            base.display()
        );
        return Ok(HashMap::new());
    };
    Ok(manifest
        .chunks
        .into_iter()
        .filter(|chunk| {
            let ours = chunk_extents(&ours, chunk.index, IMAGE_CHUNK_BYTES);
            !ours.is_empty() && ours == chunk_extents(&theirs, chunk.index, IMAGE_CHUNK_BYTES)
        })
        .map(|chunk| (chunk.index, chunk))
        .collect())
}

/// Where a run of a file's bytes lies on its device (FIEMAP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    flags: u32,
}

/// The last extent of a file.
const FIEMAP_EXTENT_LAST: u32 = 0x1;
/// The extent's blocks belong to other files too.
const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

/// The extents of `file` in order, with delayed allocations flushed first;
/// `None` when its file system does not map them.
#[cfg(target_os = "linux")]
fn extents(file: &File) -> std::io::Result<Option<Vec<Extent>>> {
    const FS_IOC_FIEMAP: u64 = 0xc020_660b;
    const FIEMAP_FLAG_SYNC: u32 = 0x1;
    const BATCH: usize = 512;
    #[repr(C)]
    struct Header {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RawExtent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }
    #[repr(C)]
    struct Request {
        header: Header,
        extents: [RawExtent; BATCH],
    }
    let mut found = Vec::new();
    let mut start = 0u64;
    loop {
        let mut request = Box::new(Request {
            header: Header {
                start,
                length: u64::MAX - start,
                flags: FIEMAP_FLAG_SYNC,
                mapped: 0,
                count: BATCH as u32,
                reserved: 0,
            },
            extents: [RawExtent::default(); BATCH],
        });
        let request_ptr: *mut Request = &mut *request;
        if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, request_ptr) } != 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL) => Ok(None),
                _ => Err(error),
            };
        }
        let mapped = request.header.mapped as usize;
        if mapped == 0 {
            return Ok(Some(found));
        }
        for raw in &request.extents[..mapped] {
            found.push(Extent {
                logical: raw.logical,
                physical: raw.physical,
                length: raw.length,
                flags: raw.flags,
            });
            start = raw.logical + raw.length;
            if raw.flags & FIEMAP_EXTENT_LAST != 0 {
                return Ok(Some(found));
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn extents(_: &File) -> std::io::Result<Option<Vec<Extent>>> {
    Ok(None)
}

/// The parts of `extents`, sorted by offset, that fall in chunk `index`,
/// clipped to it and without the flags that tell nothing of its bytes.
fn chunk_extents(extents: &[Extent], index: u64, chunk: u64) -> Vec<Extent> {
    let (start, end) = (index * chunk, (index + 1) * chunk);
    let first = extents.partition_point(|e| e.logical + e.length <= start);
    extents[first..]
        .iter()
        .take_while(|e| e.logical < end)
        .map(|e| {
            let from = e.logical.max(start);
            let to = (e.logical + e.length).min(end);
            Extent {
                logical: from,
                physical: e.physical + (from - e.logical),
                length: to - from,
                flags: e.flags & !(FIEMAP_EXTENT_LAST | FIEMAP_EXTENT_SHARED),
            }
        })
        .collect()
}

/// Writes the decompressed chunk at its offset, leaving its zero runs as
/// holes.
fn write_chunk(file: &File, offset: u64, data: &[u8]) -> std::io::Result<()> {
    for (i, run) in data.chunks(ZERO_RUN).enumerate() {
        if run.iter().any(|&b| b != 0) {
            file.write_all_at(run, offset + (i * ZERO_RUN) as u64)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
/// Pushes the volume or image at `source` as image `name`, also recorded
/// under each of `aliases`, with `scratch` holding the sparse copy of a
/// device meanwhile.
pub(super) async fn push_named(
    name: &str,
    aliases: &[String],
    source: &Path,
    scratch: &Path,
    metadata: BTreeMap<String, String>,
    base: Option<&Path>,
    api_url: &str,
) -> Result<PushReport> {
    let mut remote = Remote::connect().await?;
    remote.api_url = Some(api_url.trim_end_matches('/').to_string());
    push(&remote, name, aliases, source, scratch, metadata, base).await
}

/// Makes `target` a clone of the pulled image `base` that shares all its
/// blocks, for a round to write on while `base` stays as it was pulled;
/// `false`, leaving no `target`, when the file system cannot clone.
pub(super) fn clone_image(base: &Path, target: &Path) -> Result<bool> {
    let source = File::open(base)?;
    let size = source.metadata()?.len();
    let clone = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(target)?;
    clone.set_len(size)?;
    if clone_range(&source, &clone, 0, size)? {
        return Ok(true);
    }
    drop(clone);
    std::fs::remove_file(target)?;
    Ok(false)
}

#[cfg(target_os = "linux")]
/// Pulls image `name` into `target`, reading its chunks from S3 through the
/// HTTP API at `api_url` or from the earlier image `base`, and returns its
/// metadata.
pub(super) async fn pull_named(
    name: &str,
    target: &Path,
    api_url: &str,
    base: Option<&Path>,
) -> Result<BTreeMap<String, String>> {
    let mut remote = Remote::connect().await?;
    remote.api_url = Some(api_url.trim_end_matches('/').to_string());
    Ok(pull(&remote, name, target, DEFAULT_PULL_JOBS, base)
        .await?
        .metadata)
}

/// Where `pull` leaves the manifest of the image at `image`.
pub(super) fn manifest_path(image: &Path) -> PathBuf {
    let mut path = image.as_os_str().to_owned();
    path.push(".manifest");
    PathBuf::from(path)
}

/// An earlier image of the same layout, and which chunk each index held.
struct BaseImage {
    file: Arc<File>,
    chunks: HashMap<u64, String>,
}

impl BaseImage {
    /// `None` when `path` has no manifest or another size or chunk size.
    fn open(path: &Path, manifest: &ImageManifest) -> Option<Self> {
        let open = || -> Result<Option<Self>> {
            let base: ImageManifest = serde_json::from_slice(&std::fs::read(manifest_path(path))?)?;
            if base.version != manifest.version
                || base.size != manifest.size
                || base.chunk_bytes != manifest.chunk_bytes
            {
                return Ok(None);
            }
            Ok(Some(Self {
                file: Arc::new(File::open(path)?),
                chunks: base.chunks.into_iter().map(|c| (c.index, c.hash)).collect(),
            }))
        };
        open().unwrap_or_else(|e| {
            eprintln!("not pulling from {}: {e:#}", path.display());
            None
        })
    }

    fn holds(&self, chunk: &ImageChunk) -> bool {
        self.chunks.get(&chunk.index) == Some(&chunk.hash)
    }
}

#[cfg(target_os = "linux")]
/// The metadata image `name` was pushed with, read from its manifest alone.
pub(super) async fn metadata_named(name: &str) -> Result<BTreeMap<String, String>> {
    let data = Remote::connect()
        .await?
        .lookup(image_key(name), &format!("image named {name}"))
        .await?;
    let manifest: ImageManifest = serde_json::from_slice(&data)?;
    Ok(manifest.metadata)
}

async fn pull(
    remote: &Remote,
    name: &str,
    target: &Path,
    jobs: usize,
    base: Option<&Path>,
) -> Result<ImageManifest> {
    let started = Instant::now();
    let data = remote
        .lookup(image_key(name), &format!("image named {name}"))
        .await?;
    let manifest: ImageManifest = serde_json::from_slice(&data)?;
    if manifest.version != IMAGE_MANIFEST_VERSION {
        bail!("image {name} has manifest version {}", manifest.version);
    }
    let base = base.and_then(|path| BaseImage::open(path, &manifest));
    let fetched: Vec<ImageChunk> = manifest
        .chunks
        .iter()
        .filter(|c| !base.as_ref().is_some_and(|b| b.holds(c)))
        .cloned()
        .collect();
    let s3 = SignedChunks::new(S3_CONNECT_TIMEOUT, S3_READ_TIMEOUT)?;
    let urls = signed_urls(remote, &s3.client, &fetched).await;
    let partial = target.with_extension("partial");
    let file = Arc::new(File::create(&partial)?);
    file.set_len(manifest.size)?;
    let cloned = Arc::new(AtomicU64::new(0));
    let (chunk_bytes, size) = (manifest.chunk_bytes, manifest.size);
    let written = stream::iter(&manifest.chunks)
        .map(|chunk| {
            let (s3, urls, file) = (&s3, &urls, file.clone());
            let cloned = cloned.clone();
            let base = base
                .as_ref()
                .filter(|b| b.holds(chunk))
                .map(|b| b.file.clone());
            async move {
                let offset = chunk.index * chunk_bytes;
                if let Some(base) = base {
                    return tokio::task::spawn_blocking(move || -> Result<()> {
                        let len = chunk_bytes.min(size - offset);
                        if copy_from_base(&base, &file, offset, len)? {
                            cloned.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(())
                    })
                    .await?;
                }
                let data = fetch_chunk(remote, s3, urls.get(&chunk.hash), chunk).await?;
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let raw = zstd::bulk::decompress(&data, chunk_bytes as usize)?;
                    write_chunk(&file, offset, &raw)?;
                    Ok(())
                })
                .await?
            }
        })
        .buffer_unordered(jobs.max(1))
        .try_collect::<()>()
        .await
        .and_then(|()| Ok(file.sync_all()?));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, target)?;
    std::fs::write(manifest_path(target), serde_json::to_vec(&manifest)?)?;
    let stored: i64 = fetched.iter().map(|c| c.size).sum();
    let signed = fetched
        .iter()
        .filter(|c| urls.contains_key(&c.hash))
        .count() as u64;
    eprintln!(
        "pulled image {name} from {}: {} MB of chunks into {} MB, {} of {} chunks from S3, {} from the base, {} of them cloned, in {:.1} s",
        manifest.created_at,
        stored >> 20,
        manifest.size >> 20,
        signed - s3.fallbacks.load(Ordering::Relaxed),
        manifest.chunks.len(),
        manifest.chunks.len() - fetched.len(),
        cloned.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64()
    );
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A server on a local port that answers each connection with `answer`,
    /// or keeps it open without a word when `None`; and how many it took.
    async fn s3(answer: Option<(u16, &'static [u8])>) -> (String, Arc<AtomicU64>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/chunk", listener.local_addr().unwrap());
        let taken = Arc::new(AtomicU64::new(0));
        let counter = taken.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0u8; 1024];
                    let _ = socket.read(&mut request).await;
                    match answer {
                        Some((status, body)) => {
                            let head = format!(
                                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            let _ = socket.write_all(body).await;
                        }
                        None => tokio::time::sleep(Duration::from_secs(60)).await,
                    }
                });
            }
        });
        (url, taken)
    }

    fn quick() -> SignedChunks {
        SignedChunks::new(Duration::from_millis(500), Duration::from_millis(300)).unwrap()
    }

    const CHUNK: &[u8] = b"the compressed chunk";

    #[tokio::test]
    async fn a_chunk_comes_from_s3_when_it_answers_whole() {
        let (url, _) = s3(Some((200, CHUNK))).await;
        let chunks = quick();
        let got = chunks
            .fetch(&url, "h", &DigestInfo::from_bytes(CHUNK))
            .await;
        assert_eq!(got.as_deref(), Some(CHUNK));
        assert_eq!(chunks.fallbacks.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn s3_that_stops_sending_is_left_for_the_rest_of_the_pull() {
        let (silent, _) = s3(None).await;
        let (answering, taken) = s3(Some((200, CHUNK))).await;
        let chunks = quick();
        let digest = DigestInfo::from_bytes(CHUNK);
        let started = Instant::now();
        assert!(chunks.fetch(&silent, "a", &digest).await.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(chunks.fetch(&answering, "b", &digest).await.is_none());
        assert_eq!(
            taken.load(Ordering::SeqCst),
            0,
            "no connection after S3 went quiet"
        );
        assert_eq!(chunks.fallbacks.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn a_connection_s3_refuses_also_leaves_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = format!("http://{}/chunk", listener.local_addr().unwrap());
        drop(listener);
        let chunks = quick();
        assert!(chunks
            .fetch(&closed, "a", &DigestInfo::from_bytes(CHUNK))
            .await
            .is_none());
        assert!(chunks.unreachable.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn a_chunk_s3_lacks_or_spoils_leaves_s3_for_the_others() {
        let digest = DigestInfo::from_bytes(CHUNK);
        let chunks = quick();
        let (missing, _) = s3(Some((404, b""))).await;
        assert!(chunks.fetch(&missing, "a", &digest).await.is_none());
        let (spoilt, _) = s3(Some((200, b"other bytes"))).await;
        assert!(chunks.fetch(&spoilt, "b", &digest).await.is_none());
        assert!(!chunks.unreachable.load(Ordering::Relaxed));
        let (answering, _) = s3(Some((200, CHUNK))).await;
        assert_eq!(
            chunks.fetch(&answering, "c", &digest).await.as_deref(),
            Some(CHUNK)
        );
        assert_eq!(chunks.fallbacks.load(Ordering::Relaxed), 2);
    }

    fn sparse_image(dir: &Path, chunk: u64) -> (PathBuf, Vec<u8>, Vec<u8>) {
        let path = dir.join("image.raw");
        let file = File::create(&path).unwrap();
        file.set_len(6 * chunk).unwrap();
        let first: Vec<u8> = (0..chunk as usize / 2).map(|i| (i % 251) as u8).collect();
        let last: Vec<u8> = (0..1000).map(|i| (i % 7) as u8 + 1).collect();
        file.write_all_at(&first, 0).unwrap();
        file.write_all_at(&last, 4 * chunk + chunk - 500).unwrap();
        file.write_all_at(&vec![0u8; 4096], 2 * chunk).unwrap();
        (path, first, last)
    }

    #[derive(Default)]
    struct FakeS3 {
        held: std::sync::Mutex<HashSet<String>>,
        uploads: std::sync::Mutex<Vec<String>>,
        drops_uploads: bool,
    }

    impl ChunkStore for FakeS3 {
        async fn missing(&self, chunks: &[ImageChunk]) -> Result<Option<HashSet<String>>> {
            let held = self.held.lock().unwrap();
            Ok(Some(
                chunks
                    .iter()
                    .filter(|c| !held.contains(&c.hash))
                    .map(|c| c.hash.clone())
                    .collect(),
            ))
        }

        async fn upload(&self, digest: DigestInfo, data: Bytes) -> Result<()> {
            assert_eq!(DigestInfo::from_bytes(&data), digest);
            self.uploads.lock().unwrap().push(digest.hash_to_string());
            if !self.drops_uploads {
                self.held.lock().unwrap().insert(digest.hash_to_string());
            }
            Ok(())
        }
    }

    fn packed(file: &File, index: u64, chunk: u64, size: u64) -> ImageChunk {
        let data = pack_chunk(file, index, chunk, size).unwrap().unwrap();
        let digest = DigestInfo::from_bytes(&data);
        ImageChunk {
            index,
            hash: digest.hash_to_string(),
            size: digest.size,
        }
    }

    #[tokio::test]
    async fn a_chunk_s3_lacks_is_uploaded_whatever_the_cas_says() {
        let s3 = FakeS3::default();
        let data = Bytes::from_static(b"a chunk the server's disk still has");
        let digest = DigestInfo::from_bytes(&data);
        assert_eq!(
            store_chunk(&s3, digest, data.clone()).await.unwrap(),
            Some(true)
        );
        assert_eq!(store_chunk(&s3, digest, data).await.unwrap(), Some(false));
        assert_eq!(s3.uploads.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_image_names_only_chunks_s3_holds_inherited_ones_too() {
        let dir = tempfile::TempDir::new().unwrap();
        let chunk = 1 << 20;
        let (path, _, _) = sparse_image(dir.path(), chunk);
        let file = Arc::new(File::open(&path).unwrap());
        let size = file.metadata().unwrap().len();
        let mut chunks: Vec<ImageChunk> = [0, 4, 5]
            .iter()
            .map(|&index| packed(&file, index, chunk, size))
            .collect();
        let expired = chunks[1].clone();
        let stale_base = ImageChunk {
            hash: "0".repeat(64),
            ..chunks[2].clone()
        };
        let actual_last = chunks[2].clone();
        chunks[2] = stale_base;
        let s3 = FakeS3::default();
        s3.held.lock().unwrap().insert(chunks[0].hash.clone());

        let restored = complete_on_s3(&s3, &file, size, chunk, &mut chunks)
            .await
            .unwrap();

        assert_eq!(restored, 2);
        assert_eq!(chunks[1], expired);
        assert_eq!(chunks[2], actual_last);
        assert_eq!(s3.missing(&chunks).await.unwrap(), Some(HashSet::new()));
        assert_eq!(
            complete_on_s3(&s3, &file, size, chunk, &mut chunks)
                .await
                .unwrap(),
            0
        );

        let lossy = FakeS3 {
            drops_uploads: true,
            ..FakeS3::default()
        };
        let error = complete_on_s3(&lossy, &file, size, chunk, &mut chunks)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("still lacks 3 chunks"),
            "{error:#}"
        );
    }

    #[test]
    fn only_the_chunks_holding_data_are_cut() {
        let dir = tempfile::TempDir::new().unwrap();
        let chunk = 1 << 20;
        let (path, _, _) = sparse_image(dir.path(), chunk);
        let file = File::open(&path).unwrap();
        let size = file.metadata().unwrap().len();
        let indexes = data_chunks(&file, size, chunk).unwrap();
        assert!(indexes.starts_with(&[0]), "{indexes:?}");
        assert!(indexes.ends_with(&[4, 5]), "{indexes:?}");
        assert!(
            !indexes.contains(&1) && !indexes.contains(&3),
            "{indexes:?}"
        );
        assert_eq!(pack_chunk(&file, 2, chunk, size).unwrap(), None);
    }

    #[test]
    fn a_chunk_taken_from_the_base_keeps_its_bytes_whether_cloned_or_copied() {
        let dir = tempfile::TempDir::new().unwrap();
        let chunk = 1 << 20;
        let (path, first, last) = sparse_image(dir.path(), chunk);
        let base = File::open(&path).unwrap();
        let size = base.metadata().unwrap().len();
        let target = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("next.raw"))
            .unwrap();
        target.set_len(size).unwrap();

        let cloned = [0, 4, 5].map(|index| {
            copy_from_base(
                &base,
                &target,
                index * chunk,
                chunk.min(size - index * chunk),
            )
            .unwrap()
        });
        assert!(cloned.iter().all(|&c| c == cloned[0]), "{cloned:?}");
        let mut back = vec![0u8; size as usize];
        target.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(&back[..first.len()], first.as_slice());
        let end = (4 * chunk + chunk - 500) as usize;
        assert_eq!(&back[end..end + last.len()], last.as_slice());
        assert!(back[chunk as usize..4 * chunk as usize]
            .iter()
            .all(|&b| b == 0));
    }

    #[test]
    fn a_chunk_is_inherited_only_where_both_images_map_the_same_blocks() {
        let extent = |logical, physical, length, flags| Extent {
            logical,
            physical,
            length,
            flags,
        };
        let base = [
            extent(0, 1000, 150, FIEMAP_EXTENT_SHARED),
            extent(200, 5000, 100, FIEMAP_EXTENT_SHARED | FIEMAP_EXTENT_LAST),
        ];
        let written = [
            extent(0, 1000, 50, FIEMAP_EXTENT_SHARED),
            extent(50, 9000, 10, 0),
            extent(60, 1060, 90, FIEMAP_EXTENT_SHARED),
            extent(200, 5000, 100, FIEMAP_EXTENT_LAST),
        ];
        let same = |index| chunk_extents(&base, index, 100) == chunk_extents(&written, index, 100);
        assert!(!same(0), "a block of chunk 0 was written");
        assert!(
            same(1),
            "chunk 1 has the base's blocks past the split extent"
        );
        assert!(
            same(2),
            "the flags that tell nothing of the bytes do not count"
        );
        assert_eq!(
            chunk_extents(&base, 1, 100),
            vec![extent(100, 1100, 50, 0)],
            "clipped to the chunk"
        );
        let trimmed = [extent(0, 1000, 150, 0)];
        assert_ne!(
            chunk_extents(&base, 2, 100),
            chunk_extents(&trimmed, 2, 100),
            "a range the base had that is now a hole changed"
        );
    }

    #[test]
    fn a_clone_inherits_every_chunk_but_the_one_written_after() {
        let dir = tempfile::TempDir::new().unwrap();
        let chunk = IMAGE_CHUNK_BYTES;
        let base_path = dir.path().join("base.img");
        let base = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&base_path)
            .unwrap();
        base.set_len(3 * chunk).unwrap();
        for index in 0..3u64 {
            base.write_all_at(&vec![index as u8 + 1; 8192], index * chunk)
                .unwrap();
        }
        base.sync_all().unwrap();
        let listed: Vec<ImageChunk> = (0..3)
            .map(|index| ImageChunk {
                index,
                hash: format!("{index:064x}"),
                size: 1,
            })
            .collect();
        let manifest = ImageManifest {
            version: IMAGE_MANIFEST_VERSION,
            name: "warm/p/1".to_string(),
            created_at: String::new(),
            size: 3 * chunk,
            chunk_bytes: chunk,
            chunks: listed.clone(),
            metadata: BTreeMap::new(),
        };
        std::fs::write(
            manifest_path(&base_path),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let next = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("next.img"))
            .unwrap();
        next.set_len(3 * chunk).unwrap();
        if !copy_from_base(&base, &next, 0, 3 * chunk).unwrap() {
            assert!(
                inherited_chunks(&next, &base_path, 3 * chunk)
                    .unwrap()
                    .is_empty(),
                "a copy does not share the base's blocks"
            );
            return;
        }
        next.write_all_at(b"written by the job", chunk + 100)
            .unwrap();
        let inherited = inherited_chunks(&next, &base_path, 3 * chunk).unwrap();
        let mut indexes: Vec<u64> = inherited.keys().copied().collect();
        indexes.sort_unstable();
        assert_eq!(indexes, vec![0, 2]);
        assert_eq!(inherited[&2], listed[2]);
    }

    #[test]
    fn a_packed_chunk_writes_back_the_same_bytes_and_keeps_its_zeros_sparse() {
        let dir = tempfile::TempDir::new().unwrap();
        let chunk = 4 << 20;
        let (path, first, _) = sparse_image(dir.path(), chunk);
        let file = File::open(&path).unwrap();
        let size = file.metadata().unwrap().len();
        let packed = pack_chunk(&file, 0, chunk, size).unwrap().unwrap();
        assert_eq!(
            packed,
            pack_chunk(&file, 0, chunk, size).unwrap().unwrap(),
            "the same chunk must compress to the same blob, or generations never share one"
        );

        let out = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("out.raw"))
            .unwrap();
        out.set_len(chunk).unwrap();
        let raw = zstd::bulk::decompress(&packed, chunk as usize).unwrap();
        write_chunk(&out, 0, &raw).unwrap();
        let mut back = vec![0u8; chunk as usize];
        out.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(&back[..first.len()], first.as_slice());
        assert!(back[first.len()..].iter().all(|&b| b == 0));
        assert!(
            data_chunks(&out, chunk, 1 << 20).unwrap().len() < 4,
            "the zero half must stay a hole"
        );
    }
}
