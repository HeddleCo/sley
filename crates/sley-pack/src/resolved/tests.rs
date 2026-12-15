use super::*;
use std::io::Write;

type Visit = fn(&ResolvedObject<'_>) -> std::result::Result<(), ()>;
const VISIT: Visit = |_| Ok(());

fn entries() -> Vec<Descriptor> {
    (0..129)
        .map(|offset| Descriptor {
            offset,
            data: 0,
            end: 0,
            header: EntryHeader {
                kind: PackObjectKind::OfsDelta,
                size: 0,
            },
            base: Some(DeltaBase::Offset(0)),
            result_size: 0,
            peak: 0,
        })
        .collect()
}

fn settling<'a>(
    entries: &'a [Descriptor],
    source: &'a AtomicCancel,
    metrics: &'a ResolveMetrics,
) -> Engine<'a, 'a, Visit, ()> {
    Engine {
        pack: &[],
        entries,
        format: ObjectFormat::Sha1,
        limits: ResolveLimits::default(),
        cancel: CancelFlag::new(source),
        stop: AtomicCancel::new(),
        visit: &VISIT,
        state: Mutex::new(State {
            children: vec![],
            refs: vec![],
            output: vec![None; entries.len()],
            error: None,
            deferred: vec![128],
        }),
        metrics,
        trusted: false,
        encoded: AtomicU64::new(0),
        worker_limit: 1,
        metadata_base: 0,
        flight_wait: Mutex::new(()),
        flight_wake: Condvar::new(),
    }
}

#[test]
fn settling_checks_cancellation_before_charging_or_scanning() {
    let (source, metrics, entries) = (AtomicCancel::new(), ResolveMetrics::default(), entries());
    let engine = settling(&entries, &source, &metrics);
    source.cancel();
    let mut state = engine.state.lock().expect("settle state");
    let relaxed = engine.relax(&mut state, &[]);
    assert!(
        matches!(relaxed, Err(ResolveError::Pack(GitError::Cancelled))),
        "relaxation must observe cancellation before its first pass, got {relaxed:?}"
    );
    drop(state);
    let result = engine.settle(&[], 1, &mut |_| {}, &mut 0);
    assert!(
        matches!(result, Err(ResolveError::Pack(GitError::Cancelled))),
        "expected cancellation during settling, got {result:?}"
    );
    assert_eq!(
        metrics.resolve_ops(),
        0,
        "settling started after cancellation"
    );
}

#[test]
fn cancellation_after_relaxation_stops_the_deferred_scan() {
    let (source, metrics, entries) = (AtomicCancel::new(), ResolveMetrics::default(), entries());
    let engine = settling(&entries, &source, &metrics);
    let mut state = engine.state.lock().expect("settle state");
    engine
        .relax(&mut state, &[])
        .expect("relaxation before cancellation");
    // 129 entries settle in three batches of 64.
    assert_eq!(metrics.resolve_ops(), 3);
    source.cancel();
    let result = engine.ready(&mut state, &[]);
    assert!(
        matches!(result, Err(ResolveError::Pack(GitError::Cancelled))),
        "the deferred scan must observe mid-settle cancellation, got {result:?}"
    );
    assert_eq!(
        metrics.resolve_ops(),
        3,
        "the deferred scan charged work after cancellation"
    );
}

#[test]
fn discovery_never_decodes_past_the_charged_declared_size() {
    const SIZE: usize = 100;
    for extra in [0, 1] {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&[7; SIZE + 1][..SIZE + extra])
            .expect("compress vector");
        let pack = z.finish().expect("finish vector");
        let mut d = Descriptor {
            offset: 0,
            data: 0,
            end: 0,
            header: EntryHeader {
                kind: PackObjectKind::Blob,
                size: SIZE as u64,
            },
            base: None,
            result_size: 0,
            peak: 0,
        };
        let mut scratch = vec![0xaa; 64 * 1024];
        let mut z = Decompress::new(true);
        let result = measure(
            &pack,
            &mut d,
            ResolveLimits::default(),
            CancelFlag::never(),
            &mut scratch,
            &mut z,
        );
        if extra == 0 {
            result.expect("exact fit, Adler-32 checked after the output is full");
            assert_eq!(d.end, pack.len());
        } else {
            assert!(
                matches!(&result, Err(GitError::InvalidFormat(m)) if m == "pack declared size mismatch"),
                "{result:?}"
            );
        }
        assert_eq!(z.total_out(), SIZE as u64);
        assert!(
            scratch[SIZE..].iter().all(|&b| b == 0xaa),
            "discovery decoded a byte past its {SIZE}-byte charge (extra={extra})"
        );
    }
}

#[test]
fn exact_inflate_never_decodes_past_the_charged_size() {
    for size in [1, 100, 70_000] {
        let body: Vec<u8> = (0..=size).map(|i| (i % 251) as u8).collect();
        for extra in [1, 0] {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            z.write_all(&body[..size + extra]).expect("compress vector");
            let stream = z.finish().expect("finish vector");
            let result = parallel_index::inflate_exact(&stream, size, CancelFlag::never());
            if extra == 0 {
                let (out, consumed) = result.expect("exact fit");
                assert_eq!((out.as_slice(), consumed), (&body[..size], stream.len()));
                continue;
            }
            // A decoder given one spare byte reaches the stream end and reports
            // it; capped at the charge it can only see that more output remains.
            let message = result.expect_err("overlong stream").to_string();
            assert!(
                message.ends_with(&format!("declared {size} bytes, decoded more than {size}"))
                    || message.ends_with("truncated zlib stream"),
                "inflate decoded past its {size}-byte charge: {message}"
            );
        }
    }
}

#[test]
fn worker_metadata_overflow_is_refused_or_saturated() {
    let source = AtomicCancel::new();
    let metrics = ResolveMetrics::default();
    let mut engine = settling(&[], &source, &metrics);
    engine.limits = ResolveLimits::unlimited();
    // Overflow at the per-slot multiplication on either pointer width.
    let workers = usize::MAX / (usize::from(u16::MAX) + 1);

    assert!(matches!(
        engine.worker_metadata(workers),
        Err(GitError::ResourceLimit {
            kind: ResourceLimitKind::ResolveInFlight,
            ..
        })
    ));
    engine.trusted = true;
    assert_eq!(
        engine.worker_metadata(workers).expect("trusted estimate"),
        usize::MAX
    );
}

#[test]
fn metadata_base_overflow_is_refused_or_saturated() {
    let limits = ResolveLimits::default();
    let estimate = || checked_metadata_sum([usize::MAX - 1, 1, 1]);

    assert!(matches!(
        metadata_estimate(estimate(), limits, false),
        Err(GitError::ResourceLimit {
            kind: ResourceLimitKind::ResolveInFlight,
            ..
        })
    ));
    assert_eq!(
        metadata_estimate(estimate(), limits, true).expect("trusted estimate"),
        usize::MAX
    );
}
