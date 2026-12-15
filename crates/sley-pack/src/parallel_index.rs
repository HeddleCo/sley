//! Compatibility entry points for the resolved-object engine.
use super::*;
use flate2::{Decompress, FlushDecompress};

/// Configuration for the one pack indexing engine.
///
/// `threads` is explicit so callers and tests can prove scheduling-independent
/// output. [`Default`] uses all logical CPUs reported by the operating system.
/// Legacy options use trusted resolution with a [`PackReadLimits`] depth cap.
/// Untrusted callers opt into [`ResolveLimits`] using [`Self::with_resolve_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackIndexOptions {
    pub limits: PackReadLimits,
    threads: usize,
    resolve_limits: Option<ResolveLimits>,
}

impl PackIndexOptions {
    pub fn new(limits: PackReadLimits) -> Self {
        Self {
            limits,
            resolve_limits: None,
            threads: std::thread::available_parallelism()
                .map(|count| count.get())
                .unwrap_or(1),
        }
    }

    /// Any finite resolver limit, including depth, selects bounded resolution.
    /// Bounded resolution requires a self-contained pack and never calls the
    /// external lookup. An unresolved REF is reported with [`GitError::Unsupported`].
    pub fn with_resolve_limits(mut self, limits: ResolveLimits) -> Self {
        self.limits.max_delta_depth = limits.max_delta_depth;
        self.resolve_limits = Some(limits);
        self
    }

    pub fn resolve_limits(self) -> ResolveLimits {
        ResolveLimits {
            max_delta_depth: self.limits.max_delta_depth,
            ..self.resolve_limits.unwrap_or_else(ResolveLimits::unlimited)
        }
    }

    fn trusted(self) -> bool {
        self.resolve_limits.is_none() || self.resolve_limits().is_unlimited()
    }

    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    pub const fn threads(self) -> usize {
        self.threads
    }
}

impl Default for PackIndexOptions {
    fn default() -> Self {
        Self::new(PackReadLimits::default())
    }
}

pub(crate) fn build_parallel_index<F, P>(
    pack: &[u8],
    format: ObjectFormat,
    external: &mut F,
    options: PackIndexOptions,
    cancel: CancelFlag<'_>,
    progress: &mut P,
) -> Result<PackIndexBuild>
where
    F: FnMut(&ObjectId) -> Result<Option<EncodedObject>>,
    P: FnMut(PackIndexProgress),
{
    resolved::resolve_with_base(
        pack,
        format,
        options.threads(),
        options.resolve_limits(),
        cancel,
        &|_| Ok::<_, std::convert::Infallible>(()),
        external,
        progress,
        &ResolveMetrics::default(),
        options.trusted(),
    )
    .map_err(|e| resolved::into_git_error(e, |never| match never {}))
}

pub(crate) fn parse_parallel_pack<F>(
    pack: &[u8],
    format: ObjectFormat,
    external: &mut F,
    options: PackIndexOptions,
    cancel: CancelFlag<'_>,
) -> Result<PackFile>
where
    F: FnMut(&ObjectId) -> Result<Option<EncodedObject>>,
{
    let objects = std::sync::Mutex::new(Vec::new());
    let limits = options.resolve_limits();
    let metrics = ResolveMetrics::default();
    let built = resolved::resolve_with_base(
        pack,
        format,
        options.threads(),
        limits,
        cancel,
        &|object: &ResolvedObject<'_>| {
            metrics.charge_decoded(object.body.len() as u64, limits.max_total_decoded)?;
            objects
                .lock()
                .map_err(|_| GitError::InvalidObject("pack visitor poisoned".into()))?
                .push((
                    object.offset,
                    object.oid,
                    EncodedObject::new(object.object_type, object.body.to_vec()),
                ));
            Ok::<_, GitError>(())
        },
        external,
        &mut |_| {},
        &metrics,
        options.trusted(),
    )
    .map_err(|e| resolved::into_git_error(e, |e| e))?;
    let mut objects = objects
        .into_inner()
        .map_err(|_| GitError::InvalidObject("pack visitor poisoned".into()))?;
    objects.sort_unstable_by_key(|object| object.0);
    let mut entries = Vec::new();
    for (index, (offset, oid, object)) in objects.into_iter().enumerate() {
        let end = built
            .entries
            .get(index + 1)
            .map_or(pack.len() - format.raw_len(), |next| next.offset as usize);
        let mut cursor = offset as usize;
        let header = parse_entry_header(pack, &mut cursor)?;
        parse_entry_base(pack, &mut cursor, offset, format, header.kind)?;
        entries.push(PackObject {
            entry: PackEntry {
                oid,
                offset,
                compressed_size: (end - cursor) as u64,
                uncompressed_size: object.body.len() as u64,
            },
            object,
        });
    }
    Ok(PackFile {
        version: u32_be(&pack[4..8]),
        entries,
        checksum: built.pack_checksum,
    })
}

pub(crate) fn inflate_exact(
    compressed: &[u8],
    expected: usize,
    cancel: CancelFlag<'_>,
) -> Result<(Vec<u8>, usize)> {
    let mut output = reserve_inflate_output(expected)?;
    // The output slice is exactly the charged size, whatever spare capacity the
    // allocator returned: once it is full, an empty slice still reaches the
    // stream end but decodes nothing more.
    output.resize(expected, 0);
    let consumed = inflate_stream(compressed, expected, cancel, |z, input, written| {
        z.decompress(input, &mut output[written..], FlushDecompress::None)
    })?;
    Ok((output, consumed))
}

pub(crate) fn inflate_trusted(
    compressed: &[u8],
    expected: usize,
    cancel: CancelFlag<'_>,
) -> Result<(Vec<u8>, usize)> {
    let mut output = reserve_inflate_output(expected)?;
    let consumed = inflate_stream(compressed, expected, cancel, |z, input, _| {
        z.decompress_vec(input, &mut output, FlushDecompress::None)
    })?;
    Ok((output, consumed))
}

fn reserve_inflate_output(expected: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(expected)
        .map_err(|_| GitError::InvalidObject("could not allocate pack object".into()))?;
    Ok(output)
}

fn inflate_stream(
    compressed: &[u8],
    expected: usize,
    cancel: CancelFlag<'_>,
    mut step: impl FnMut(
        &mut Decompress,
        &[u8],
        usize,
    ) -> std::result::Result<Status, flate2::DecompressError>,
) -> Result<usize> {
    let mut decompress = Decompress::new(true);
    let mut input = compressed;
    loop {
        cancel.check()?;
        let before_in = decompress.total_in();
        let before_out = decompress.total_out();
        let status = step(&mut decompress, input, before_out as usize)
            .map_err(|error| GitError::InvalidObject(format!("zlib inflate failed: {error}")))?;
        let consumed = (decompress.total_in() - before_in) as usize;
        let produced = (decompress.total_out() - before_out) as usize;
        let written = decompress.total_out() as usize;
        input = input.get(consumed..).ok_or_else(|| {
            GitError::InvalidObject("zlib consumed beyond pack entry input".into())
        })?;
        match status {
            flate2::Status::StreamEnd if written == expected => {
                return Ok(decompress.total_in() as usize);
            }
            flate2::Status::StreamEnd => {
                return Err(GitError::InvalidObject(format!(
                    "pack object declared {expected} bytes, decoded {written}"
                )));
            }
            _ if consumed == 0 && produced == 0 && written == expected && !input.is_empty() => {
                return Err(GitError::InvalidObject(format!(
                    "pack object declared {expected} bytes, decoded more than {expected}"
                )));
            }
            _ if consumed == 0 && produced == 0 => {
                return Err(GitError::InvalidObject("truncated zlib stream".into()));
            }
            _ => {}
        }
    }
}

pub(crate) fn object_type_for_kind(kind: PackObjectKind) -> Result<ObjectType> {
    match kind {
        PackObjectKind::Commit => Ok(ObjectType::Commit),
        PackObjectKind::Tree => Ok(ObjectType::Tree),
        PackObjectKind::Blob => Ok(ObjectType::Blob),
        PackObjectKind::Tag => Ok(ObjectType::Tag),
        PackObjectKind::OfsDelta | PackObjectKind::RefDelta => Err(GitError::InvalidFormat(
            "delta entry cannot be used as an object type".into(),
        )),
    }
}

pub(crate) fn cancellable_object_id_bytes(
    object_type: ObjectType,
    body: &[u8],
    format: ObjectFormat,
    cancel: CancelFlag<'_>,
) -> Result<ObjectId> {
    cancel.check()?;
    #[cfg(feature = "fetch-profile")]
    let _oid_span = sley_core::fetch_profile::Span::enter(sley_core::fetch_profile::Stage::OidHash);
    let mut digest = StreamingDigest::new(format);
    digest.update(object_type.as_str().as_bytes());
    digest.update(b" ");
    digest.update(body.len().to_string().as_bytes());
    digest.update(b"\0");
    for chunk in body.chunks(256 * 1024) {
        cancel.check()?;
        digest.update(chunk);
    }
    let oid = digest.finalize()?;
    #[cfg(feature = "fetch-profile")]
    {
        sley_core::fetch_profile::add_count(sley_core::fetch_profile::Stage::OidHash, 1);
        sley_core::fetch_profile::add_bytes(
            sley_core::fetch_profile::Stage::OidHash,
            body.len() as u64,
        );
        drop(_oid_span);
    }
    Ok(oid)
}
