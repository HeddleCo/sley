use super::*;

#[test]
fn settling_checks_cancellation_before_charging_or_scanning() {
    let source = AtomicCancel::new();
    let metrics = ResolveMetrics::default();
    let entries: Vec<_> = (0..129)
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
        })
        .collect();
    let engine = Engine {
        pack: &[],
        entries: &entries,
        format: ObjectFormat::Sha1,
        limits: ResolveLimits::default(),
        cancel: CancelFlag::new(&source),
        stop: AtomicCancel::new(),
        visit: &|_: &ResolvedObject<'_>| Ok::<_, ()>(()),
        state: Mutex::new(State {
            children: vec![],
            refs: vec![],
            output: vec![None; entries.len()],
            error: None,
            deferred: vec![128],
        }),
        metrics: &metrics,
        trusted: false,
        encoded: AtomicU64::new(0),
        worker_limit: 1,
        metadata_base: 0,
        flight_wait: Mutex::new(()),
        flight_wake: Condvar::new(),
    };
    source.cancel();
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
