//! Public visitor contract, malformed format vectors and bounded-memory scenarios.
use flate2::{Compression, write::ZlibEncoder};
use sley_core::{AtomicCancel, CancelFlag, GitError, ObjectFormat, digest_bytes};
use sley_object::{EncodedObject, ObjectType};
use sley_pack::{
    PackFile, PackIndex, PackIndexOptions, ResolveError, ResolveLimits, ResolveMetrics,
    ResolvedObject, resolve_pack, resolve_pack_with_metrics,
};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Barrier;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (n & 127) as u8;
        n >>= 7;
        out.push(byte | if n == 0 { 0 } else { 128 });
        if n == 0 {
            break;
        }
    }
}
fn header(kind: u8, mut size: u64, out: &mut Vec<u8>) {
    let first = kind << 4 | (size & 15) as u8;
    size >>= 4;
    out.push(first | if size == 0 { 0 } else { 128 });
    while size != 0 {
        let byte = (size & 127) as u8;
        size >>= 7;
        out.push(byte | if size == 0 { 0 } else { 128 });
    }
}
fn compressed(body: &[u8], out: &mut Vec<u8>) {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(body).expect("compress vector");
    out.extend(z.finish().expect("finish vector"));
}
fn finish(pack: Vec<u8>, count: u32) -> Vec<u8> {
    finish_as(pack, count, ObjectFormat::Sha1)
}
fn finish_as(mut pack: Vec<u8>, count: u32, format: ObjectFormat) -> Vec<u8> {
    pack[8..12].copy_from_slice(&count.to_be_bytes());
    let checksum = digest_bytes(format, &pack).expect("checksum vector");
    pack.extend_from_slice(checksum.as_bytes());
    pack
}
fn pack_start() -> Vec<u8> {
    b"PACK\0\0\0\x02\0\0\0\0".to_vec()
}
fn ofs(distance: usize, out: &mut Vec<u8>) {
    let mut n = distance;
    let mut bytes = vec![(n & 127) as u8];
    n >>= 7;
    while n != 0 {
        n -= 1;
        bytes.push((n & 127) as u8 | 128);
        n >>= 7;
    }
    out.extend(bytes.into_iter().rev());
}
fn delta(size: usize, marker: u8) -> Vec<u8> {
    let mut d = Vec::new();
    varint(size as u64, &mut d);
    varint(size as u64, &mut d);
    if size == 1 {
        d.extend([1, marker]);
        return d;
    }
    // Copy all but the final byte, then insert the replacement byte.
    let mut remaining = size - 1;
    while remaining != 0 {
        let n = remaining.min(0xff_ffff);
        d.push(0xf0);
        d.extend([
            (n & 255) as u8,
            ((n >> 8) & 255) as u8,
            ((n >> 16) & 255) as u8,
        ]);
        remaining -= n;
    }
    d.extend([1, marker]);
    d
}
fn append_delta(pack: &mut Vec<u8>, base: usize, size: usize, marker: u8) -> usize {
    let offset = pack.len();
    let d = delta(size, marker);
    header(6, d.len() as u64, pack);
    ofs(offset - base, pack);
    compressed(&d, pack);
    offset
}
fn chains(roots: usize, depth: usize, size: usize, branching: bool) -> Vec<u8> {
    let mut pack = pack_start();
    let mut count = 0;
    for root in 0..roots {
        let mut parent = pack.len();
        header(3, size as u64, &mut pack);
        compressed(&vec![root as u8; size], &mut pack);
        count += 1;
        let mut ancestors = Vec::new();
        for level in 1..=depth {
            ancestors.push(parent);
            parent = append_delta(&mut pack, parent, size, level as u8);
            count += 1;
        }
        if branching {
            for (level, parent) in ancestors.into_iter().enumerate() {
                append_delta(&mut pack, parent, size, 128 + level as u8);
                count += 1;
            }
        }
    }
    finish(pack, count)
}
fn error(pack: &[u8], limits: ResolveLimits) -> String {
    pack_message(
        resolve_pack(
            pack,
            ObjectFormat::Sha1,
            2,
            limits,
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
        )
        .expect_err("vector must be refused"),
    )
}
fn pack_message(error: ResolveError<()>) -> String {
    match error {
        ResolveError::Pack(e) => e.to_string(),
        ResolveError::Visitor(()) => panic!("no failing visitor"),
        ResolveError::ResolveOps { limit, attempted } => {
            format!("resolve_ops budget {limit} exceeded at operation {attempted}")
        }
        ResolveError::ExternalBaseUnsupported { witness_oid } => {
            format!(
                "bounded pack resolution requires a self-contained pack (unresolved REF witness {witness_oid})"
            )
        }
        _ => panic!("unexpected resolve error"),
    }
}
fn apply(base: &[u8], d: &[u8]) -> Vec<u8> {
    fn take(d: &[u8], i: &mut usize) -> u64 {
        let mut n = 0;
        let mut shift = 0;
        loop {
            let b = d[*i];
            *i += 1;
            n |= u64::from(b & 127) << shift;
            if b & 128 == 0 {
                return n;
            }
            shift += 7;
        }
    }
    let mut i = 0;
    assert_eq!(take(d, &mut i), base.len() as u64);
    let expected = take(d, &mut i);
    let mut out = Vec::new();
    while i < d.len() {
        let op = d[i];
        i += 1;
        if op & 128 == 0 {
            assert_ne!(op, 0);
            out.extend_from_slice(&d[i..i + op as usize]);
            i += op as usize;
        } else {
            let mut offset = 0usize;
            let mut size = 0usize;
            for bit in 0..7 {
                if op & (1 << bit) != 0 {
                    let b = d[i] as usize;
                    i += 1;
                    if bit < 4 {
                        offset |= b << (bit * 8);
                    } else {
                        size |= b << ((bit - 4) * 8);
                    }
                }
            }
            if size == 0 {
                size = 65536;
            }
            out.extend_from_slice(&base[offset..offset + size]);
        }
    }
    assert_eq!(out.len() as u64, expected);
    out
}

#[test]
fn real_packs_match_original_indexes_and_visit_once_with_reproducible_instructions() {
    for (pack, expected, format) in [
        (
            include_bytes!("fixtures/resolved/sha1.pack").as_slice(),
            include_bytes!("fixtures/resolved/sha1.idx").as_slice(),
            ObjectFormat::Sha1,
        ),
        (
            include_bytes!("fixtures/resolved/sha256.pack").as_slice(),
            include_bytes!("fixtures/resolved/sha256.idx").as_slice(),
            ObjectFormat::Sha256,
        ),
    ] {
        for threads in [1, 2, 16] {
            for live in [0, 1024, ResolveLimits::default().max_live_base_bytes] {
                let seen = Mutex::new(HashMap::new());
                let caller = std::thread::current().id();
                let built = resolve_pack(
                    pack,
                    format,
                    threads,
                    ResolveLimits::default().with_max_live_base_bytes(live),
                    CancelFlag::never(),
                    &|o: &ResolvedObject<'_>| {
                        assert_ne!(std::thread::current().id(), caller, "visits run on workers");
                        assert_eq!(
                            EncodedObject::new(o.object_type, o.body.to_vec())
                                .object_id(format)
                                .expect("hash body"),
                            o.oid
                        );
                        let value = (
                            o.body.to_vec(),
                            o.delta
                                .as_ref()
                                .map(|d| (d.base, d.base_offset, d.instructions.to_vec())),
                            o.oid,
                            o.depth,
                        );
                        assert!(
                            seen.lock().expect("seen").insert(o.offset, value).is_none(),
                            "entry visited twice"
                        );
                        Ok::<_, ()>(())
                    },
                )
                .expect("resolve real Git pack");
                assert_eq!(
                    built.index, expected,
                    "original engine index, threads={threads}, live={live}"
                );
                let seen = seen.into_inner().expect("seen");
                assert_eq!(seen.len(), built.entries.len());
                assert_eq!(
                    seen.len(),
                    u32::from_be_bytes(pack[8..12].try_into().expect("count")) as usize
                );
                let mut deltas = 0;
                for (body, delta, _, depth) in seen.values() {
                    if let Some((base, offset, instructions)) = delta {
                        let (base_body, _, base_oid, base_depth) = &seen[offset];
                        assert_eq!(base, base_oid);
                        assert_eq!(*depth, base_depth + 1);
                        assert_eq!(apply(base_body, instructions), *body);
                        deltas += 1;
                    } else {
                        assert_eq!(*depth, 0);
                    }
                }
                assert!(deltas > 0, "fixture must exercise deltas");
                let legacy = PackIndex::write_v2_for_pack_with_options(
                    pack,
                    format,
                    |_| Ok(None),
                    PackIndexOptions::default().with_threads(threads),
                    CancelFlag::never(),
                    |_| {},
                )
                .expect("compatibility wrapper");
                assert_eq!(legacy, built);
            }
        }
    }
}

#[test]
fn forward_ref_chain_and_duplicate_oids_visit_each_entry() {
    let size = 32;
    let depth = 6;
    let bodies: Vec<_> = (0..=depth)
        .map(|n| {
            let mut b = vec![0; size];
            b[size - 1] = n;
            b
        })
        .collect();
    let ids: Vec<_> = bodies
        .iter()
        .map(|b| {
            EncodedObject::new(ObjectType::Blob, b.clone())
                .object_id(ObjectFormat::Sha1)
                .expect("oid")
        })
        .collect();
    let mut p = pack_start();
    for n in (1..=depth as usize).rev() {
        let d = delta(size, n as u8);
        header(7, d.len() as u64, &mut p);
        p.extend_from_slice(ids[n - 1].as_bytes());
        compressed(&d, &mut p);
    }
    for _ in 0..2 {
        header(3, size as u64, &mut p);
        compressed(&bodies[0], &mut p);
    }
    let p = finish(p, u32::from(depth) + 2);
    for threads in [1, 2, 16] {
        let seen = Mutex::new(HashMap::new());
        let built = resolve_pack(
            &p,
            ObjectFormat::Sha1,
            threads,
            ResolveLimits::default().with_max_live_base_bytes(0),
            CancelFlag::never(),
            &|o| {
                assert_eq!(o.oid, ids[o.depth as usize]);
                assert_eq!(o.body, bodies[o.depth as usize]);
                if let Some(d) = &o.delta {
                    assert_eq!(d.base, ids[o.depth as usize - 1]);
                    assert_eq!(apply(&bodies[o.depth as usize - 1], d.instructions), o.body);
                }
                assert!(
                    seen.lock()
                        .expect("seen")
                        .insert(o.offset, o.delta.as_ref().map(|d| (d.base, d.base_offset)))
                        .is_none()
                );
                Ok::<_, ()>(())
            },
        )
        .expect("forward refs resolved from final root");
        assert_eq!(built.entries.len(), depth as usize + 2);
        let seen = seen.into_inner().expect("seen");
        assert_eq!(seen.len(), depth as usize + 2);
        for (base_oid, base_offset) in seen.values().flatten() {
            assert!(
                built
                    .entries
                    .iter()
                    .any(|entry| entry.offset == *base_offset && entry.oid == *base_oid)
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn status_bytes(field: &str) -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("read process peak");
    let kb = status
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .expect("VmHWM")
        .split_whitespace()
        .next()
        .expect("peak number")
        .parse::<usize>()
        .expect("parse peak");
    kb * 1024
}
#[cfg(target_os = "linux")]
fn peak_bytes() -> usize {
    status_bytes("VmHWM:")
}
#[cfg(target_os = "linux")]
fn memory_child(name: &str) -> bool {
    if std::env::var("SLEY_RESOLVE_MEMORY_CHILD").ok().as_deref() == Some(name) {
        return true;
    }
    let result = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", name, "--nocapture"])
        .env("SLEY_RESOLVE_MEMORY_CHILD", name)
        .output()
        .expect("memory subprocess");
    println!("{}", String::from_utf8_lossy(&result.stdout));
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    false
}
#[test]
fn declared_size_bomb_is_refused_before_allocation() {
    #[cfg(target_os = "linux")]
    if !memory_child("declared_size_bomb_is_refused_before_allocation") {
        return;
    }
    let mut p = pack_start();
    header(3, 1 << 40, &mut p);
    compressed(b"", &mut p);
    let p = finish(p, 1);
    #[cfg(target_os = "linux")]
    let before = peak_bytes();
    assert!(error(&p, ResolveLimits::default()).contains("max_object_bytes"));
    // A huge instruction stream is bounded independently of its tiny result.
    let mut instructions = pack_start();
    header(3, 0, &mut instructions);
    compressed(b"", &mut instructions);
    let at = instructions.len();
    header(6, 1 << 40, &mut instructions);
    ofs(at - 12, &mut instructions);
    compressed(&[0, 0], &mut instructions);
    assert!(error(&finish(instructions, 2), ResolveLimits::default()).contains("max_object_bytes"));
    #[cfg(target_os = "linux")]
    {
        let peak = peak_bytes();
        println!(
            "bomb: peak={peak} bytes, growth={} bytes",
            peak.saturating_sub(before)
        );
        assert!(peak.saturating_sub(before) < 8 * 1024 * 1024);
    }
}
#[test]
fn delta_result_bomb_and_running_budgets_are_checked_before_visits() {
    #[cfg(target_os = "linux")]
    if !memory_child("delta_result_bomb_and_running_budgets_are_checked_before_visits") {
        return;
    }
    #[cfg(target_os = "linux")]
    let before = peak_bytes();
    #[cfg(target_os = "linux")]
    let virtual_before = status_bytes("VmPeak:");
    let mut p = pack_start();
    header(3, 4, &mut p);
    compressed(b"base", &mut p);
    let mut d = vec![4];
    varint(1 << 40, &mut d);
    header(6, d.len() as u64, &mut p);
    let distance = p.len() - 1 - 12;
    ofs(distance, &mut p);
    compressed(&d, &mut p);
    let p = finish(p, 2);
    // Isolate the per-object allocation guard from the separate running cap.
    let diagnostic = error(
        &p,
        ResolveLimits::default().with_max_total_decoded(u64::MAX),
    );
    #[cfg(target_os = "linux")]
    {
        let peak = peak_bytes();
        println!(
            "delta-result bomb: peak={peak}, growth={}",
            peak.saturating_sub(before)
        );
        assert!(peak.saturating_sub(before) < 8 * 1024 * 1024);
        let virtual_growth = status_bytes("VmPeak:").saturating_sub(virtual_before);
        println!("delta-result bomb: peak virtual growth={virtual_growth}");
        assert!(
            virtual_growth < 8 * 1024 * 1024,
            "declared result reserved virtual memory before refusal"
        );
    }
    assert!(diagnostic.contains("max_object_bytes"));
    let p = chains(1, 2, 32, false);
    for (limits, field) in [
        (ResolveLimits::default().with_max_objects(2), "max_objects"),
        (
            ResolveLimits::default().with_max_total_decoded(45),
            "max_total_decoded",
        ),
    ] {
        let calls = AtomicUsize::new(0);
        let e = resolve_pack(
            &p,
            ObjectFormat::Sha1,
            2,
            limits,
            CancelFlag::never(),
            &|_| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
        )
        .expect_err("budget error");
        assert!(pack_message(e).contains(field));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
}
#[test]
fn depth_51_is_refused_before_visiting_the_deep_object() {
    let p = chains(1, 51, 32, false);
    let count = AtomicUsize::new(0);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|o| {
            assert!(o.depth <= 50);
            count.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("depth-51 refused");
    assert!(
        matches!(
            e,
            ResolveError::DeltaDepth {
                depth: 51,
                limit: 50,
                ..
            }
        ),
        "expected typed depth refusal, got {e:?}"
    );
    assert_eq!(count.load(Ordering::Relaxed), 51);
    assert!(
        resolve_pack(
            &p,
            ObjectFormat::Sha1,
            1,
            ResolveLimits::default().with_max_delta_depth(51),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(())
        )
        .is_ok()
    );
}
#[test]
fn thin_pack_is_an_unresolved_base_error() {
    let mut p = pack_start();
    let d = delta(32, 1);
    header(7, d.len() as u64, &mut p);
    p.extend_from_slice(&[42; 20]);
    compressed(&d, &mut p);
    let p = finish(p, 1);
    let thin = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    );
    assert!(
        matches!(thin, Err(ResolveError::ExternalBaseUnsupported { witness_oid }) if witness_oid.as_bytes() == [42; 20]),
        "expected typed external SHA-1 base refusal, got {thin:?}"
    );

    let mut late = pack_start();
    header(3, 4, &mut late);
    compressed(b"base", &mut late);
    header(7, 2, &mut late);
    late.extend([77; 20]);
    compressed(&[4, 0], &mut late);
    let late = finish(late, 2);
    let seen = AtomicUsize::new(0);
    let staged = Mutex::new(Vec::new());
    let result = resolve_pack(
        &late,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|o| {
            assert!(o.delta.is_none());
            staged.lock().expect("provisional store").push(o.oid);
            seen.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    );
    assert!(
        matches!(result, Err(ResolveError::ExternalBaseUnsupported { witness_oid }) if witness_oid.as_bytes() == [77; 20]),
        "an unresolved suffix must not return an index"
    );
    assert_eq!(
        seen.load(Ordering::Relaxed),
        1,
        "valid-prefix visitor effects stay provisional"
    );
    let mut admitted = Vec::new();
    let mut staged = staged.into_inner().expect("staging store");
    if result.is_ok() {
        admitted.append(&mut staged);
    } else {
        staged.clear();
    }
    assert!(
        admitted.is_empty(),
        "thin suffix must discard provisional admission"
    );
    assert!(staged.is_empty());
    println!("late thin pack: 1 provisional callback, 0 admitted objects, no returned index");
}

#[test]
fn truncation_and_trailing_bytes_are_errors() {
    let p = chains(1, 2, 32, false);
    for end in [0, 12, p.len() - 1] {
        assert!(error(&p[..end], ResolveLimits::default()).contains("pack"));
    }
    // Valid checksum, incomplete zlib member: checksum rejection cannot mask this.
    let mut truncated = p[..p.len() - 20 - 2].to_vec();
    truncated[8..12].copy_from_slice(&3u32.to_be_bytes());
    let truncated = finish(truncated, 3);
    let calls = AtomicUsize::new(0);
    let e = resolve_pack(
        &truncated,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("truncation is caught in discovery");
    assert!(pack_message(e).contains("truncated"));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "discovery must complete before visits"
    );
    let mut trailing = p[..p.len() - 20].to_vec();
    trailing.push(0);
    let trailing = finish(trailing, 3);
    assert!(error(&trailing, ResolveLimits::default()).contains("trailing"));
}
fn invalid_pack_reason(p: &[u8], format: ObjectFormat, expected: &str) {
    let result = resolve_pack(
        p,
        format,
        1,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    );
    assert!(
        matches!(&result, Err(ResolveError::Pack(
            GitError::InvalidFormat(message) | GitError::InvalidObject(message)
        )) if message.contains(expected)),
        "expected {expected:?}, got {result:?}"
    );
}

#[test]
fn mismatched_delta_base_size_is_rejected() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut p = pack_start();
        header(3, 1, &mut p);
        compressed(b"x", &mut p);
        let distance = p.len() - 12;
        // The literal applies successfully if the base-size guard is absent.
        let d = [2, 1, 1, b'y'];
        header(6, d.len() as u64, &mut p);
        ofs(distance, &mut p);
        compressed(&d, &mut p);
        invalid_pack_reason(&finish_as(p, 2, format), format, "delta base size mismatch");
    }
}

#[test]
fn corrupt_adler32_is_rejected() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut p = pack_start();
        header(3, 1, &mut p);
        compressed(b"x", &mut p);
        *p.last_mut().expect("Adler-32 byte") ^= 1;
        invalid_pack_reason(&finish_as(p, 1, format), format, "invalid pack zlib stream");
    }
}

#[test]
fn corrupt_pack_trailer_is_rejected() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut p = pack_start();
        header(3, 1, &mut p);
        compressed(b"x", &mut p);
        let mut p = finish_as(p, 1, format);
        *p.last_mut().expect("pack trailer byte") ^= 1;
        invalid_pack_reason(&p, format, "pack checksum mismatch");
    }
}

#[test]
fn unsupported_pack_version_is_rejected() {
    let mut p = pack_start();
    p[7] = 4;
    header(3, 1, &mut p);
    compressed(b"x", &mut p);
    invalid_pack_reason(
        &finish(p, 1),
        ObjectFormat::Sha1,
        "unsupported pack version",
    );
}

#[test]
fn reserved_pack_object_types_are_rejected() {
    for kind in [0, 5] {
        let mut p = pack_start();
        header(kind, 1, &mut p);
        compressed(b"x", &mut p);
        invalid_pack_reason(
            &finish(p, 1),
            ObjectFormat::Sha1,
            &format!("invalid pack object type {kind}"),
        );
    }
}

#[test]
fn sha256_thin_pack_preserves_full_external_base_oid() {
    let format = ObjectFormat::Sha256;
    let mut p = pack_start();
    let d = [1, 1, 1, b'x'];
    header(7, d.len() as u64, &mut p);
    let mut expected = [42; 32];
    expected[31] = 77;
    p.extend_from_slice(&expected);
    compressed(&d, &mut p);
    let result = resolve_pack(
        &finish_as(p, 1, format),
        format,
        1,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    );
    assert!(
        matches!(result, Err(ResolveError::ExternalBaseUnsupported { witness_oid }) if witness_oid.as_bytes() == expected),
        "expected typed external SHA-256 base refusal, got {result:?}"
    );
}

#[test]
fn settling_charges_each_relaxation_batch_and_deferred_scan() {
    const ROOTS: usize = 128;
    const WORK_BEFORE_SETTLE: u64 = 2 * ROOTS as u64 + 4;
    let mut p = chains(ROOTS, 0, 1, false);
    p.truncate(p.len() - 20);
    let parent = append_delta(&mut p, 12, 1, 1);
    let deferred = append_delta(&mut p, parent, 1, 2);
    let p = finish(p, ROOTS as u32 + 2);
    for max_resolve_ops in WORK_BEFORE_SETTLE..=WORK_BEFORE_SETTLE + 4 {
        let metrics = ResolveMetrics::default();
        let result = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            1,
            ResolveLimits::default()
                .with_max_delta_depth(1)
                .with_max_resolve_ops(max_resolve_ops),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        );
        if max_resolve_ops == WORK_BEFORE_SETTLE + 4 {
            assert!(
                matches!(result, Err(ResolveError::DeltaDepth { offset, depth: 2, limit: 1 }) if offset == deferred as u64),
                "expected a depth refusal after settling, got {result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(ResolveError::ResolveOps { limit, attempted }) if limit == max_resolve_ops && attempted == max_resolve_ops + 1),
                "settling exceeded the op budget {max_resolve_ops}, got {result:?}"
            );
        }
        assert_eq!(metrics.resolve_ops(), max_resolve_ops);
    }
}

#[test]
fn caller_cancellation_and_visitor_failure_preserve_first_error() {
    let p = chains(16, 2, 32, false);
    let source = AtomicCancel::new();
    let count = AtomicUsize::new(0);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default(),
        CancelFlag::new(&source),
        &|_| {
            count.fetch_add(1, Ordering::Relaxed);
            source.cancel();
            Ok::<_, ()>(())
        },
    )
    .expect_err("mid-pass cancel");
    assert!(matches!(e, ResolveError::Pack(GitError::Cancelled)));
    assert_eq!(count.load(Ordering::Relaxed), 1);
    source.clear();
    #[derive(Debug, PartialEq)]
    struct Stop(u8);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default(),
        CancelFlag::new(&source),
        &|_| Err(Stop(7)),
    )
    .expect_err("visitor error");
    assert!(matches!(e, ResolveError::Visitor(Stop(7))));
    assert!(
        !source.is_cancelled(),
        "visitor error set the caller's cancel flag"
    );
    source.cancel();
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default(),
        CancelFlag::new(&source),
        &|_| -> Result<(), ()> { panic!("pre-cancelled visitor must not run") },
    )
    .expect_err("pre-cancelled");
    assert!(matches!(e, ResolveError::Pack(GitError::Cancelled)));
}
#[cfg(target_os = "linux")]
#[test]
fn live_base_bound_is_shared_and_replay_stays_within_peak_memory() {
    if !memory_child("live_base_bound_is_shared_and_replay_stays_within_peak_memory") {
        return;
    }
    const WORKERS: usize = 16;
    const DEPTH: usize = 20;
    const SIZE: usize = 1024 * 1024;
    let p = chains(WORKERS, DEPTH, SIZE, true);
    let barrier = Barrier::new(WORKERS);
    let visits = AtomicUsize::new(0);
    let baseline = peak_bytes();
    let built = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        WORKERS,
        ResolveLimits::default().with_max_live_base_bytes(8 * SIZE),
        CancelFlag::never(),
        &|o| {
            visits.fetch_add(1, Ordering::Relaxed);
            if o.depth as usize == DEPTH && o.body.last() == Some(&(DEPTH as u8)) {
                barrier.wait();
            }
            Ok::<_, ()>(())
        },
    )
    .expect("bounded replay succeeds");
    assert_eq!(visits.load(Ordering::Relaxed), WORKERS * (1 + 2 * DEPTH));
    let peak = peak_bytes();
    println!(
        "live bases: baseline={baseline}, peak={peak}, cap={} bytes (16 workers)",
        8 * SIZE
    );
    assert!(
        peak < 110 * SIZE,
        "retained bases exceeded shared gate: peak={peak}"
    );
    let no_cache = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        WORKERS,
        ResolveLimits::default().with_max_live_base_bytes(0),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    )
    .expect("zero-cache fallback");
    assert_eq!(built, no_cache);
}

#[cfg(target_os = "linux")]
#[test]
fn last_dependent_releases_base_before_visiting_child() {
    if !memory_child("last_dependent_releases_base_before_visiting_child") {
        return;
    }
    let p = chains(1, 50, 1024 * 1024, false);
    let metrics = ResolveMetrics::default();
    resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default()
            .with_max_live_base_bytes(100 * 1024 * 1024)
            .with_max_resolve_ops(152),
        CancelFlag::never(),
        &|_| {
            assert_eq!(
                metrics.live_base_bytes(),
                0,
                "parent retained during child visit"
            );
            Ok::<_, ()>(())
        },
        &metrics,
    )
    .expect("chain resolves");
    assert_eq!(
        metrics.resolve_ops(),
        152,
        "last dependent used its flight base through apply"
    );
    assert_eq!(metrics.live_base_bytes(), 0);
    let peak = peak_bytes();
    println!("last-dependent release: peak={peak} bytes");
    assert!(
        peak < 24 * 1024 * 1024,
        "completed ancestors still retained: {peak}"
    );
    let fanout = chains(1, 1, 32, true);
    let metrics = ResolveMetrics::default();
    resolve_pack_with_metrics(
        &fanout,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default().with_max_live_base_bytes(32),
        CancelFlag::never(),
        &|o| {
            if o.body.last() == Some(&128) {
                assert_eq!(
                    metrics.live_base_bytes(),
                    0,
                    "last fan-out base survives into its child visitor"
                );
            }
            Ok::<_, ()>(())
        },
        &metrics,
    )
    .expect("last sibling releases its cached base before visit");
    assert_eq!(
        (metrics.live_base_bytes(), metrics.in_flight_bytes()),
        (0, 0)
    );
    // A retained reader keeps the live charge even if a faulty early release
    // clears the node. Another branch must still find that retained ancestor
    // while the last direct child is applying a long instruction stream.
    // The small branch has two children: its second child must replay through
    // the root, so clearing that root before the large apply adds a forbidden op.
    const RESULT: usize = 16 * 1024 * 1024;
    let mut pack = pack_start();
    header(3, 1, &mut pack);
    compressed(&[0], &mut pack);
    let small = append_delta(&mut pack, 12, 1, 1);
    append_delta(&mut pack, small, 1, 2);
    append_delta(&mut pack, small, 1, 3);
    let mut instructions = Vec::with_capacity(2 * RESULT + 8);
    varint(1, &mut instructions);
    varint(RESULT as u64, &mut instructions);
    for _ in 0..RESULT {
        instructions.extend([0x90, 1]);
    }
    let at = pack.len();
    header(6, instructions.len() as u64, &mut pack);
    ofs(at - 12, &mut pack);
    compressed(&instructions, &mut pack);
    drop(instructions);
    let pack = finish(pack, 5);
    let metrics = ResolveMetrics::default();
    let cancel = AtomicCancel::new();
    let seen_small = std::sync::atomic::AtomicBool::new(false);
    let result = resolve_pack_with_metrics(
        &pack,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default()
            .with_max_live_base_bytes(1)
            .with_max_resolve_ops(16),
        CancelFlag::new(&cancel),
        &|o| {
            if o.offset == small as u64 {
                let start = std::time::Instant::now();
                while metrics.resolve_ops() < 10 {
                    assert!(
                        start.elapsed() < std::time::Duration::from_secs(30),
                        "other worker did not enter apply"
                    );
                    std::thread::yield_now();
                }
                assert_eq!(
                    metrics.live_base_bytes(),
                    1,
                    "apply must still hold the base"
                );
                seen_small.store(true, Ordering::Relaxed);
            }
            Ok::<_, ()>(())
        },
        &metrics,
    );
    assert!(seen_small.load(Ordering::Relaxed));
    result.expect("a sibling replay finds the base throughout the last direct apply");
    assert_eq!(metrics.resolve_ops(), 16);
    assert_eq!(metrics.in_flight_bytes(), 0);
    assert_eq!(metrics.live_base_bytes(), 0);
    println!("last-dependent apply overlap: ops=16, flight=0, live=0");
}

#[test]
fn replay_work_cannot_exceed_the_shared_decoded_budget() {
    const SIZE: usize = 65536;
    let mut p = pack_start();
    let base = p.len();
    header(3, SIZE as u64, &mut p);
    compressed(&vec![0; SIZE], &mut p);
    for _ in 0..32 {
        let at = p.len();
        let mut d = Vec::new();
        varint(SIZE as u64, &mut d);
        varint(0, &mut d);
        header(6, d.len() as u64, &mut p);
        ofs(at - base, &mut p);
        compressed(&d, &mut p);
    }
    let p = finish(p, 33);
    let calls = AtomicUsize::new(0);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default()
            .with_max_total_decoded((3 * SIZE + 1024) as u64)
            .with_max_live_base_bytes(0),
        CancelFlag::never(),
        &|_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("repeated root inflation must spend work budget");
    assert!(pack_message(e).contains("max_total_decoded"));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        3,
        "the first child uses the local base; refuse before the third root inflation"
    );
}

#[test]
fn replayed_delta_result_budget_is_shared_across_workers() {
    const SIZE: usize = 65536;
    // Each root's work fits the limit by itself, but the sixteen subtrees
    // together do not. The barrier prevents one worker consuming all roots.
    let p = chains(16, 4, SIZE, true);
    let barrier = Barrier::new(16);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default()
            .with_max_total_decoded((180 * SIZE) as u64)
            .with_max_live_base_bytes(0),
        CancelFlag::never(),
        &|o| {
            if o.depth == 0 {
                barrier.wait();
            }
            Ok::<_, ()>(())
        },
    )
    .expect_err("replayed delta results must spend a shared budget");
    assert!(pack_message(e).contains("max_total_decoded"));
}

#[test]
fn overflowing_entry_and_delta_size_varints_are_refused() {
    let mut p = pack_start();
    // The final 0x10 at shift 60 represents 2^64, not an empty body.
    p.push(0xb0);
    p.extend([0x80; 8]);
    p.push(0x10);
    compressed(b"", &mut p);
    assert!(error(&finish(p, 1), ResolveLimits::default()).contains("pack size overflow"));
    for result in [false, true] {
        let mut p = pack_start();
        header(3, 0, &mut p);
        compressed(b"", &mut p);
        let at = p.len();
        let mut d = Vec::new();
        if result {
            d.push(0);
        }
        d.extend([0x80; 9]);
        d.push(2); // 2 << 63 must not wrap to zero.
        if !result {
            d.push(0);
        }
        header(6, d.len() as u64, &mut p);
        ofs(at - 12, &mut p);
        compressed(&d, &mut p);
        assert!(error(&finish(p, 2), ResolveLimits::default()).contains("delta size overflow"));
    }
}

#[test]
fn delta_commands_cannot_overrun_or_avoid_making_progress() {
    fn vector(base: &[u8], instructions: &[u8]) -> Vec<u8> {
        let mut p = pack_start();
        header(3, base.len() as u64, &mut p);
        compressed(base, &mut p);
        let at = p.len();
        header(6, instructions.len() as u64, &mut p);
        ofs(at - 12, &mut p);
        compressed(instructions, &mut p);
        finish(p, 2)
    }
    #[cfg(target_os = "linux")]
    if !memory_child("delta_commands_cannot_overrun_or_avoid_making_progress") {
        return;
    }
    let base = vec![0; 65536];
    let mut copies = Vec::new();
    varint(65536, &mut copies);
    varint(0, &mut copies);
    copies.resize(copies.len() + 4096, 0x80);
    #[cfg(target_os = "linux")]
    let before = peak_bytes();
    let e = error(&vector(&base, &copies), ResolveLimits::default());
    #[cfg(target_os = "linux")]
    {
        let peak = peak_bytes();
        println!(
            "copy overrun: peak={peak}, growth={}",
            peak.saturating_sub(before)
        );
        assert!(
            peak.saturating_sub(before) < 8 * 1024 * 1024,
            "copy output grew beyond its declared zero bytes"
        );
    }
    assert!(e.contains("exceed declared result"));
    for (base, d, diagnostic) in [
        (
            b"abcd".as_slice(),
            vec![4, 1, 0x90, 4],
            "exceed declared result",
        ),
        (b"abcd".as_slice(), vec![4, 1, 0x91, 4, 1], "exceeds base"),
        (
            b"abcd".as_slice(),
            vec![4, 1, 2, b'x'],
            "exceeds delta data",
        ),
        (b"abcd".as_slice(), vec![4, 0, 0], "reserved zero command"),
        (b"abcd".as_slice(), vec![4, 1], "result size mismatch"),
    ] {
        let seen = AtomicUsize::new(0);
        let e = resolve_pack(
            &vector(base, &d),
            ObjectFormat::Sha1,
            1,
            ResolveLimits::default(),
            CancelFlag::never(),
            &|o| {
                assert!(o.delta.is_none(), "invalid delta was visited");
                seen.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
        )
        .expect_err("invalid instructions cannot return a partial index");
        assert!(pack_message(e).contains(diagnostic), "{diagnostic}");
        assert_eq!(seen.load(Ordering::Relaxed), 1);
    }
    // A copy opcode with a zero size means 64 KiB in Git, not zero work.
    let base = vec![42; 65536];
    let mut d = Vec::new();
    varint(65536, &mut d);
    varint(65536, &mut d);
    d.push(0x80);
    let p = vector(&base, &d);
    let seen = AtomicUsize::new(0);
    resolve_pack(
        &p,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|o| {
            assert_eq!(o.body, base);
            seen.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect("zero size copy is a bounded 64 KiB copy");
    assert_eq!(seen.load(Ordering::Relaxed), 2);
    let mut huge = vec![4, 0];
    huge.resize(4096, 0x80);
    assert!(
        error(
            &vector(b"abcd", &huge),
            ResolveLimits::default().with_max_object_bytes(1024)
        )
        .contains("max_object_bytes")
    );
}

#[test]
fn cyclic_or_missing_offsets_and_ref_bases_never_produce_an_index() {
    for (distance, diagnostic) in [(0, "cycle"), (1, "not found"), (13, "before pack start")] {
        let mut p = pack_start();
        header(6, 2, &mut p);
        ofs(distance, &mut p);
        compressed(&[0, 0], &mut p);
        assert!(error(&finish(p, 1), ResolveLimits::default()).contains(diagnostic));
    }
    let mut p = pack_start();
    for oid in [1, 2] {
        header(7, 2, &mut p);
        p.extend([oid; 20]);
        compressed(&[0, 0], &mut p);
    }
    assert!(error(&finish(p, 2), ResolveLimits::default()).contains("unresolved REF witness"));
}

#[test]
fn caller_admission_rejection_is_preserved_without_returning_a_build() {
    #[derive(Debug, PartialEq)]
    struct AdmissionRejected;
    let p = include_bytes!("fixtures/resolved/sha1.pack");
    let cancel = AtomicCancel::new();
    let calls = AtomicUsize::new(0);
    let result = resolve_pack(
        p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default(),
        CancelFlag::new(&cancel),
        &|o| {
            // Heddle runs sha1dc over this canonical header and body here. This test
            // models rejection by that caller-owned verifier, not the sha1dc algorithm.
            let header = format!("{} {}\0", o.object_type.as_str(), o.body.len());
            assert!(header.ends_with('\0'));
            calls.fetch_add(1, Ordering::Relaxed);
            Err(AdmissionRejected)
        },
    );
    assert!(matches!(
        result,
        Err(ResolveError::Visitor(AdmissionRejected))
    ));
    assert!(!cancel.is_cancelled());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn many_empty_objects_are_bounded_before_metadata_allocation() {
    if !memory_child("many_empty_objects_are_bounded_before_metadata_allocation") {
        return;
    }
    let one = sley_pack::PackFile::write_undeltified(
        &[EncodedObject::new(ObjectType::Blob, Vec::new())],
        ObjectFormat::Sha1,
    )
    .expect("real empty-object writer")
    .pack;
    // A format-conformance vector with repeated physical entries. The body and
    // zlib member are taken unchanged from the real writer.
    let mut p = pack_start();
    p.extend(one[12..one.len() - 20].repeat(8192));
    let p = finish(p, 8192);
    let before = peak_bytes();
    let calls = AtomicUsize::new(0);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default()
            .with_max_objects(4096)
            .with_max_total_decoded(0),
        CancelFlag::never(),
        &|_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("count bound before metadata");
    assert!(pack_message(e).contains("max_objects"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(peak_bytes().saturating_sub(before) < 8 * 1024 * 1024);
    let built = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default()
            .with_max_objects(8192)
            .with_max_total_decoded(0),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    )
    .expect("zero decoded bytes still charge metadata count");
    assert_eq!(built.entries.len(), 8192);
}

#[cfg(target_os = "linux")]
#[test]
fn embedded_zlib_members_have_linear_discovery_cpu_cost() {
    if !memory_child("embedded_zlib_members_have_linear_discovery_cpu_cost") {
        return;
    }
    // Thousands of plausible entry headers/zlib members inside a single stored
    // blob: the old every-offset path inflates 4 GiB of irrelevant candidates.
    let mut candidate = Vec::new();
    header(3, 1024 * 1024, &mut candidate);
    let mut nested = ZlibEncoder::new(Vec::new(), Compression::best());
    nested
        .write_all(&vec![0; 1024 * 1024])
        .expect("nested zero body");
    candidate.extend(nested.finish().expect("nested member"));

    let body = candidate.repeat(4096);
    let mut p = pack_start();
    header(3, body.len() as u64, &mut p);
    let mut z = ZlibEncoder::new(Vec::new(), Compression::none());
    z.write_all(&body).expect("stored outer member");
    p.extend(z.finish().expect("stored member end"));
    let p = finish(p, 1);
    let result = bounded_cpu("crafted nested-member pack", |cancel| {
        resolve_pack(
            &p,
            ObjectFormat::Sha1,
            16,
            ResolveLimits::default(),
            cancel,
            &|o| {
                assert_eq!(o.body, body);
                Ok::<_, ()>(())
            },
        )
    });
    assert_eq!(
        result
            .expect("real member only; no speculative candidate work")
            .entries
            .len(),
        1
    );
}

#[cfg(target_os = "linux")]
// Cancel `work` after eight seconds, so a stalled schedule fails instead of hanging.
fn watchdog<R>(work: impl FnOnce(CancelFlag<'_>) -> R) -> R {
    let source = AtomicCancel::new();
    let done = (Mutex::new(false), std::sync::Condvar::new());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let lock = done.0.lock().expect("watchdog");
            let (guard, timeout) = done
                .1
                .wait_timeout_while(lock, std::time::Duration::from_secs(8), |finished| {
                    !*finished
                })
                .expect("watchdog wait");
            if timeout.timed_out() && !*guard {
                source.cancel();
            }
        });
        let result = work(CancelFlag::new(&source));
        *done.0.lock().expect("finish") = true;
        done.1.notify_one();
        result
    })
}

#[cfg(target_os = "linux")]
fn bounded_cpu<R>(label: &str, work: impl FnOnce(CancelFlag<'_>) -> R) -> R {
    fn ticks() -> u64 {
        let s = std::fs::read_to_string("/proc/self/stat").expect("process CPU ticks");
        let fields: Vec<_> = s
            .rsplit_once(')')
            .expect("stat command")
            .1
            .split_whitespace()
            .collect();
        fields[11].parse::<u64>().expect("user ticks")
            + fields[12].parse::<u64>().expect("system ticks")
    }
    let hz = std::process::Command::new("getconf")
        .arg("CLK_TCK")
        .output()
        .expect("clock ticks");
    assert!(hz.status.success());
    let hz = String::from_utf8(hz.stdout)
        .expect("tick text")
        .trim()
        .parse::<u64>()
        .expect("tick rate");
    let start = ticks();
    let result = watchdog(work);
    let spent = ticks() - start;
    println!("{label}: CPU ticks={spent}, bound={}", 4 * hz);
    assert!(spent <= 4 * hz, "CPU exceeded linear-input budget");
    result
}

#[cfg(target_os = "linux")]
#[test]
fn many_missing_ref_bases_have_linear_lookup_cpu_cost() {
    if !memory_child("many_missing_ref_bases_have_linear_lookup_cpu_cost") {
        return;
    }
    const COUNT: u32 = 32768;
    let mut member = Vec::new();
    compressed(&[0, 0], &mut member);
    let mut p = pack_start();
    for i in 0..COUNT {
        header(7, 2, &mut p);
        let mut oid = [0; 20];
        oid[..4].copy_from_slice(&i.to_be_bytes());
        p.extend(oid);
        p.extend_from_slice(&member);
    }
    let p = finish(p, COUNT);
    let visits = AtomicUsize::new(0);
    let result = bounded_cpu("distinct missing REF bases", |cancel| {
        resolve_pack(
            &p,
            ObjectFormat::Sha1,
            16,
            ResolveLimits::default(),
            cancel,
            &|_| {
                visits.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
        )
    });
    assert!(
        pack_message(result.expect_err("thin pack returns no index"))
            .contains("unresolved REF witness")
    );
    assert_eq!(visits.load(Ordering::Relaxed), 0);
}

#[test]
fn low_output_deflate_replay_spends_encoded_work_budget() {
    let mut p = pack_start();
    header(3, 1, &mut p);
    p.extend([0x78, 0x01]);
    for _ in 0..8192 {
        p.extend([0, 0, 0, 255, 255]);
    }
    // Final stored block containing x, followed by Adler-32(x).
    p.extend([1, 1, 0, 254, 255, b'x', 0, 0x79, 0, 0x79]);
    for _ in 0..32 {
        let at = p.len();
        header(6, 2, &mut p);
        ofs(at - 12, &mut p);
        compressed(&[1, 0], &mut p);
    }
    let p = finish(p, 33);
    let visits = AtomicUsize::new(0);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default()
            .with_max_total_decoded(256)
            .with_max_live_base_bytes(0),
        CancelFlag::never(),
        &|_| {
            visits.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("encoded replay work must also be bounded");
    assert!(pack_message(e).contains("max_total_decoded"));
    assert_eq!(
        visits.load(Ordering::Relaxed),
        2,
        "the first child uses the local base; refuse before replaying the low-output base"
    );
}

#[test]
fn trusted_legacy_defaults_remain_unlimited_and_explicit_caps_apply() {
    let p = chains(1, 2, 64, false);
    let capped = ResolveLimits::default().with_max_total_decoded(128);
    let defaults = PackIndexOptions::default();
    assert_eq!(defaults.resolve_limits().max_total_decoded, u64::MAX);
    assert_eq!(defaults.resolve_limits().max_object_bytes, u64::MAX);
    assert_eq!(defaults.resolve_limits().max_objects, usize::MAX);
    assert_eq!(defaults.resolve_limits().max_resolve_ops, u64::MAX);
    assert_eq!(defaults.resolve_limits().max_in_flight_bytes, usize::MAX);
    let run = |options| {
        PackIndex::write_v2_for_pack_with_options(
            &p,
            ObjectFormat::Sha1,
            |_| Ok(None),
            options,
            CancelFlag::never(),
            |_| {},
        )
    };
    assert!(
        run(defaults.with_resolve_limits(capped))
            .expect_err("explicit 128-byte cap")
            .to_string()
            .contains("max_total_decoded")
    );
    assert!(
        PackFile::parse_with_options(&p, ObjectFormat::Sha1, defaults.with_resolve_limits(capped))
            .expect_err("explicit parse cap")
            .to_string()
            .contains("max_total_decoded")
    );
    let expected = run(defaults).expect("trusted default index");
    assert_eq!(
        PackIndex::write_v2_for_pack(&p, ObjectFormat::Sha1).expect("legacy index"),
        expected
    );
    let parsed = PackFile::parse(&p, ObjectFormat::Sha1).expect("trusted parse");
    assert_eq!(parsed.entries.len(), 3);
    for threads in [1, 2, 16] {
        assert_eq!(
            run(defaults.with_threads(threads)).expect("trusted thread count"),
            expected
        );
    }
    println!(
        "trusted defaults: unlimited; explicit 128-byte cap refused; 192 decoded bytes accepted by both legacy paths"
    );
}

#[test]
fn in_flight_gate_serializes_sixteen_roots_and_bounds_peak_memory() {
    #[cfg(target_os = "linux")]
    if !memory_child("in_flight_gate_serializes_sixteen_roots_and_bounds_peak_memory") {
        return;
    }
    const SIZE: usize = 8 * 1024 * 1024;
    const GATE: usize = 3 * SIZE;
    const BASES: usize = SIZE;
    let p = chains(16, 1, SIZE, false);
    for threads in [1, 2, 16] {
        let metrics = ResolveMetrics::default();
        let calls = AtomicUsize::new(0);
        let built = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            threads,
            ResolveLimits::default()
                .with_max_in_flight_bytes(GATE)
                .with_max_live_base_bytes(BASES),
            CancelFlag::never(),
            &|o| {
                let held = o.body.len() + o.delta.as_ref().map_or(0, |d| d.instructions.len());
                assert!(
                    metrics.in_flight_bytes() >= held,
                    "lease released while callback borrows buffers"
                );
                calls.fetch_add(1, Ordering::Relaxed);
                if o.depth == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok::<_, ()>(())
            },
            &metrics,
        )
        .expect("workers serialize within one shared gate");
        println!(
            "flight: peak={}, gate={GATE}, after={}",
            metrics.peak_in_flight_bytes(),
            metrics.in_flight_bytes()
        );
        #[cfg(target_os = "linux")]
        {
            let peak = peak_bytes();
            // Isolated child: 64 MiB covers the input, test builder, allocator,
            // thread stacks, zlib state and metadata for these 32 objects.
            let bound = GATE + BASES + 64 * 1024 * 1024;
            println!("flight RSS: peak={peak}, gate+live+64MiB={bound}");
            assert!(peak < bound, "in-flight working memory exceeded RSS bound");
        }
        assert!(
            metrics.peak_in_flight_bytes() <= GATE,
            "in-flight counter exceeded shared gate"
        );
        assert_eq!(metrics.in_flight_bytes(), 0);
        assert_eq!(metrics.live_base_bytes(), 0);
        assert!(metrics.peak_live_base_bytes() <= BASES);
        assert_eq!(calls.load(Ordering::Relaxed), 32);
        assert_eq!(built.entries.len(), 32);
    }
}

fn wait_for(done: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done() {
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

#[test]
fn flight_reservations_release_after_errors_and_parked_waiters_observe_cancel() {
    // Each chain's peak fills the gate, so the second root's worker must park.
    let p = chains(2, 1, 32768, false);
    let gate = 2 * 32768 + delta(32768, 1).len();
    for visitor_error in [false, true] {
        let metrics = ResolveMetrics::default();
        let cancel = AtomicCancel::new();
        let (calls, parked, left) = (
            AtomicUsize::new(0),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        let result = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            16,
            ResolveLimits::default().with_max_in_flight_bytes(gate),
            CancelFlag::new(&cancel),
            &|_| {
                calls.fetch_add(1, Ordering::Relaxed);
                parked.store(
                    wait_for(|| metrics.flight_waiters() == 1),
                    Ordering::Release,
                );
                if visitor_error {
                    return Err(7);
                }
                cancel.cancel();
                // This visitor still holds the whole gate: only cancellation frees the waiter.
                left.store(
                    wait_for(|| metrics.flight_waiters() == 0),
                    Ordering::Release,
                );
                Ok(())
            },
            &metrics,
        );
        assert!(
            parked.load(Ordering::Acquire),
            "no worker parked at the full gate"
        );
        assert_eq!(
            left.load(Ordering::Acquire),
            !visitor_error,
            "the parked waiter must leave on cancellation while the gate is still held"
        );
        if visitor_error {
            assert!(
                matches!(result, Err(ResolveError::Visitor(7))),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(ResolveError::Pack(GitError::Cancelled))),
                "a parked waiter must leave on cancellation, got {result:?}"
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(cancel.is_cancelled(), !visitor_error);
        assert_eq!(
            (metrics.in_flight_bytes(), metrics.flight_waiters()),
            (0, 0),
            "all workspace leases and waiters must drop on error"
        );
    }
    let metrics = ResolveMetrics::default();
    let err = resolve_pack_with_metrics(
        &chains(1, 1, 32768, false),
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default().with_max_in_flight_bytes(1),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect_err("one workspace cannot fit");
    assert!(pack_message(err).contains("max_in_flight_bytes"));
    assert_eq!(metrics.peak_in_flight_bytes(), 0);
    let calls = AtomicUsize::new(0);
    let e = resolve_pack(
        &chains(1, 1, 32768, false),
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default().with_max_in_flight_bytes(2 * 32768),
        CancelFlag::never(),
        &|_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
    )
    .expect_err("two bodies alone leave no room for the delta stream");
    assert!(pack_message(e).contains("max_in_flight_bytes"));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "a chain over the gate is refused before its root is visited"
    );
    println!(
        "flight: a parked waiter left on cancel while the gate was held; errors release all leases; oversized chains refused before any visit"
    );
}

#[test]
fn gate_contention_never_forces_a_replay_at_an_exact_one_step_gate() {
    const SIZE: usize = 32;
    let p = chains(2, 1, SIZE, false);
    let stream = delta(SIZE, 1).len() as u64;
    let step = 2 * SIZE + stream as usize;
    // Serial work: discovery 2*(32+stream) and 4 ops; resolution 2 roots, 2 inflated
    // streams and 2 applies; no replay.
    let decoded = 2 * (SIZE as u64 + stream) + 2 * (2 * SIZE as u64 + stream);
    let limits = ResolveLimits::default()
        .with_max_in_flight_bytes(step)
        .with_max_total_decoded(decoded)
        .with_max_resolve_ops(10);
    for threads in [1, 2, 4, 16] {
        for run in 0..10 {
            let metrics = ResolveMetrics::default();
            let roots = AtomicUsize::new(0);
            let result = resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                limits,
                CancelFlag::never(),
                &|o| {
                    if o.depth == 0 && threads > 1 {
                        roots.fetch_add(1, Ordering::AcqRel);
                        // Hold this root until the other one is visited too (both
                        // bases held at once) or its worker parks at the gate.
                        let both = || roots.load(Ordering::Acquire) == 2;
                        if !wait_for(|| both() || metrics.flight_waiters() != 0) {
                            return Err(());
                        }
                    }
                    Ok(())
                },
                &metrics,
            );
            let built = result.unwrap_or_else(|e| {
                panic!("threads={threads}, run={run}: a pack that fits serially failed: {e:?}")
            });
            assert_eq!(built.objects.len(), 4);
            assert_eq!(
                (metrics.resolve_ops(), metrics.decoded_bytes()),
                (10, decoded),
                "threads={threads}, run={run}: contention replayed a base"
            );
            assert!(metrics.peak_in_flight_bytes() <= step);
            assert_eq!(
                (metrics.in_flight_bytes(), metrics.flight_waiters()),
                (0, 0)
            );
        }
        println!(
            "one-step gate: threads={threads}, 10/10 accepted at the serial budget (ops=10, decoded={decoded})"
        );
    }
}

#[test]
fn decoded_meter_counts_discovery_resolution_replay_and_parse_at_the_boundary() {
    const SIZE: usize = 32;
    let mut p = pack_start();
    header(3, SIZE as u64, &mut p);
    compressed(&[0; SIZE], &mut p);
    let parent = append_delta(&mut p, 12, SIZE, 1);
    append_delta(&mut p, parent, SIZE, 2);
    append_delta(&mut p, parent, SIZE, 3);
    let p = finish(p, 4);
    let stream = delta(SIZE, 0).len() as u64;
    let discovery = SIZE as u64 + 3 * stream;
    let resolution = 4 * SIZE as u64 + 3 * stream;
    let replay = 2 * SIZE as u64 + stream;
    let total = discovery + resolution + replay;
    let limits = ResolveLimits::default()
        .with_max_live_base_bytes(0)
        .with_max_total_decoded(total);
    for limit in [total, total - 1] {
        let metrics = ResolveMetrics::default();
        let result = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            1,
            limits.with_max_total_decoded(limit),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        );
        if limit == total {
            assert_eq!(result.expect("exact decoded budget").objects.len(), 4);
            assert_eq!(
                metrics.decoded_bytes(),
                total,
                "shared discovery, resolution and replay"
            );
        } else {
            assert!(
                matches!(result, Err(ResolveError::Pack(GitError::ResourceLimit {
                    kind: sley_core::ResourceLimitKind::ResolveTotalDecoded, attempted, ..
                })) if attempted == total),
                "one byte over the decoded budget must fail, got {result:?}"
            );
            assert_eq!(metrics.decoded_bytes(), total - SIZE as u64);
        }
    }

    let parsed_total = total + 4 * SIZE as u64;
    let options = |limit| {
        PackIndexOptions::default()
            .with_threads(1)
            .with_resolve_limits(limits.with_max_total_decoded(limit))
    };
    assert_eq!(
        PackFile::parse_with_options(&p, ObjectFormat::Sha1, options(parsed_total))
            .expect("exact shared parse budget")
            .entries
            .len(),
        4
    );
    let parsed = PackFile::parse_with_options(&p, ObjectFormat::Sha1, options(parsed_total - 1));
    assert!(
        matches!(parsed, Err(GitError::ResourceLimit {
            kind: sley_core::ResourceLimitKind::ResolveTotalDecoded, attempted, ..
        }) if attempted == parsed_total),
        "one byte over the shared parse budget must fail, got {parsed:?}"
    );
}

#[test]
fn an_overlong_stream_at_the_exact_discovery_budget_never_passes_the_cap() {
    const SIZE: usize = 64;
    for extra in [0, 1] {
        let mut p = pack_start();
        header(3, SIZE as u64, &mut p);
        compressed(&[9; SIZE + 1][..SIZE + extra], &mut p);
        let p = finish(p, 1);
        for limit in [SIZE as u64, 2 * SIZE as u64] {
            let metrics = ResolveMetrics::default();
            let result = resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                2,
                ResolveLimits::default().with_max_total_decoded(limit),
                CancelFlag::never(),
                &|_| Ok::<_, ()>(()),
                &metrics,
            );
            let decoded = if extra == 0 && limit == 2 * SIZE as u64 {
                assert_eq!(result.expect("exact fit").objects.len(), 1);
                limit
            } else if extra == 0 {
                assert!(
                    matches!(result, Err(ResolveError::Pack(GitError::ResourceLimit {
                        kind: sley_core::ResourceLimitKind::ResolveTotalDecoded, attempted, ..
                    })) if attempted == 2 * SIZE as u64),
                    "{result:?}"
                );
                SIZE as u64
            } else {
                assert!(
                    matches!(&result, Err(ResolveError::Pack(GitError::InvalidFormat(m))) if m == "pack declared size mismatch"),
                    "{result:?}"
                );
                SIZE as u64
            };
            assert_eq!(metrics.decoded_bytes(), decoded);
            assert!(metrics.decoded_bytes() <= limit);
        }
    }
    println!(
        "exact discovery budget: an overlong stream is refused at its declared size; decoded never passes the cap"
    );
}

#[test]
fn bounded_resolution_refuses_an_external_base_without_looking_it_up_or_charging_it() {
    const SIZE: usize = 1024;
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let base = EncodedObject::new(ObjectType::Blob, vec![9; SIZE]);
        let oid = base.object_id(format).expect("base oid");
        let stream = delta(SIZE, 1);
        let mut p = pack_start();
        header(7, stream.len() as u64, &mut p);
        p.extend_from_slice(oid.as_bytes());
        compressed(&stream, &mut p);
        let p = finish_as(p, 1, format);
        // Exactly the pack's own discovery: its stream's declared size and one
        // op, and no in-flight bytes. Any charge for the base trips a budget.
        let limits = ResolveLimits::default()
            .with_max_total_decoded(stream.len() as u64)
            .with_max_resolve_ops(1)
            .with_max_in_flight_bytes(0);
        let metrics = ResolveMetrics::default();
        let result = resolve_pack_with_metrics(
            &p,
            format,
            4,
            limits,
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        );
        assert!(
            matches!(&result, Err(ResolveError::ExternalBaseUnsupported { witness_oid: o }) if *o == oid),
            "{format:?}: {result:?}"
        );
        let spent = (
            metrics.decoded_bytes(),
            metrics.resolve_ops(),
            metrics.peak_in_flight_bytes(),
            metrics.peak_live_base_bytes(),
        );
        assert_eq!(spent, (stream.len() as u64, 1, 0, 0), "{format:?}");
        // The same policy through the index wrapper never calls the lookup,
        // even though it holds the base.
        let mut lookups = 0;
        let result = PackIndex::write_v2_for_pack_with_options(
            &p,
            format,
            |_| {
                lookups += 1;
                Ok(Some(base.clone()))
            },
            PackIndexOptions::default()
                .with_threads(4)
                .with_resolve_limits(limits),
            CancelFlag::never(),
            |_| {},
        );
        assert!(
            matches!(&result, Err(GitError::Unsupported(m)) if m.contains(&oid.to_string())),
            "{format:?}: {result:?}"
        );
        assert_eq!(
            lookups, 0,
            "{format:?}: the bounded resolver called the lookup"
        );
        // The trusted wrapper keeps resolving thin packs through its lookup.
        let built = PackIndex::write_v2_for_pack_with_options(
            &p,
            format,
            |_| Ok(Some(base.clone())),
            PackIndexOptions::default().with_threads(4),
            CancelFlag::never(),
            |_| {},
        )
        .expect("trusted thin pack");
        assert_eq!(built.entries.len(), 1);
    }
    println!("external base: typed refusal, 0 lookups, charges = the pack's own discovery only");
}

#[test]
fn an_explicit_depth_limit_refuses_external_lookup() {
    let format = ObjectFormat::Sha1;
    let base = EncodedObject::new(ObjectType::Blob, vec![1]);
    let oid = base.object_id(format).expect("external base OID");
    let mut pack = pack_start();
    append_ref_delta(&mut pack, oid.as_bytes(), 2);
    let pack = finish(pack, 1);
    let options = PackIndexOptions::default().with_threads(1);
    let mut lookups = 0;
    let result = PackIndex::write_v2_for_pack_with_options(
        &pack,
        format,
        |_| {
            lookups += 1;
            Ok(Some(base.clone()))
        },
        options.with_resolve_limits(ResolveLimits::unlimited().with_max_delta_depth(1)),
        CancelFlag::never(),
        |_| {},
    );
    assert_eq!(lookups, 0, "depth-only policy called the external lookup");
    assert!(
        matches!(result, Err(GitError::Unsupported(_))),
        "{result:?}"
    );
    assert!(matches!(
        PackFile::parse_with_options(
            &pack,
            format,
            options.with_resolve_limits(ResolveLimits::unlimited().with_max_delta_depth(1)),
        ),
        Err(GitError::Unsupported(_))
    ));
    PackIndex::write_v2_for_pack_with_options(
        &pack,
        format,
        |_| Ok(Some(base.clone())),
        options.with_resolve_limits(ResolveLimits::unlimited()),
        CancelFlag::never(),
        |_| {},
    )
    .expect("an explicitly unlimited policy still resolves a trusted thin pack");
}

fn append_ref_delta(pack: &mut Vec<u8>, base: &[u8], marker: u8) {
    let stream = delta(1, marker);
    header(7, stream.len() as u64, pack);
    pack.extend_from_slice(base);
    compressed(&stream, pack);
}

#[test]
fn thin_chain_reports_the_unresolved_ref_witness_even_when_its_base_is_packed() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let mut bases = [1, 2].map(|marker| {
            let object = EncodedObject::new(ObjectType::Blob, vec![marker]);
            (object.object_id(format).expect("base OID"), marker)
        });
        bases.sort_unstable();
        let [(packed_oid, packed_marker), (external_oid, external_marker)] = bases;
        let mut pack = pack_start();
        append_ref_delta(&mut pack, external_oid.as_bytes(), packed_marker);
        append_ref_delta(&mut pack, packed_oid.as_bytes(), 3);
        let pack = finish_as(pack, 2, format);
        let limits = ResolveLimits::default();
        let err = resolve_pack(&pack, format, 2, limits, CancelFlag::never(), &|_| {
            Ok::<_, std::convert::Infallible>(())
        })
        .expect_err("unresolved thin chain");
        assert!(
            matches!(err, ResolveError::ExternalBaseUnsupported { witness_oid } if witness_oid == packed_oid),
            "{err:?}"
        );
        let message = format!(
            "bounded pack resolution requires a self-contained pack (unresolved REF witness {packed_oid})"
        );
        assert_eq!(err.to_string(), message);
        let err = PackIndex::write_v2_for_pack_with_options(
            &pack,
            format,
            |_| panic!("bounded resolver looked up a base"),
            PackIndexOptions::default().with_resolve_limits(limits),
            CancelFlag::never(),
            |_| {},
        )
        .expect_err("bounded index refuses the thin chain");
        assert!(
            matches!(err, GitError::Unsupported(ref m) if *m == message),
            "{err:?}"
        );
        let completed = PackFile::parse_thin(&pack, format, |oid| {
            Ok((*oid == external_oid)
                .then(|| EncodedObject::new(ObjectType::Blob, vec![external_marker])))
        })
        .expect("only the external OID is needed to resolve the packed witness base");
        assert_eq!(completed.entries[0].entry.oid, packed_oid);
        assert_eq!(completed.entries[0].object.body, [packed_marker]);
        assert_eq!(completed.entries[1].object.body, [3]);
    }
}

#[test]
fn physical_count_refusal_is_typed_before_any_metadata() {
    let mut p = pack_start();
    p.resize(1024 - 20, 0);
    let p = finish(p, 4_000_000);
    let room = (1024 - 20 - 12) / 9;
    let metrics = ResolveMetrics::default();
    let result = resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default().with_max_objects(4_194_304),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    );
    assert!(
        matches!(result, Err(ResolveError::Pack(GitError::ResourceLimit {
            kind: sley_core::ResourceLimitKind::ResolveObjects, limit, attempted: 4_000_000
        })) if limit == room),
        "{result:?}"
    );
    assert_eq!(
        metrics.peak_metadata_bytes(),
        0,
        "descriptors were reserved before the count check"
    );
}

#[test]
fn unrelated_large_blob_does_not_inflate_delta_workspace() {
    use sley_core::ResourceLimitKind::ResolveInFlight;
    const LARGE: usize = 700 * 1024;
    const SMALL: usize = 400 * 1024;
    let mut p = pack_start();
    header(3, LARGE as u64, &mut p);
    compressed(&vec![0; LARGE], &mut p);
    let parent = p.len();
    header(3, SMALL as u64, &mut p);
    compressed(&vec![0; SMALL], &mut p);
    append_delta(&mut p, parent, SMALL, 1);
    let p = finish(p, 3);
    let need = 2 * SMALL + delta(SMALL, 1).len();
    for gate in [1024 * 1024, need, need - 1] {
        let metrics = ResolveMetrics::default();
        let result = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            2,
            ResolveLimits::default().with_max_in_flight_bytes(gate),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        );
        if gate >= need {
            assert_eq!(
                result
                    .expect("unrelated large blob and delta both fit")
                    .objects
                    .len(),
                3
            );
        } else {
            assert!(
                matches!(result, Err(ResolveError::Pack(GitError::ResourceLimit {
                    kind: ResolveInFlight, limit, attempted
                })) if limit == gate as u64 && attempted == need as u64),
                "workspace must refuse the over-limit chain, got {result:?}"
            );
        }
        assert!(metrics.peak_in_flight_bytes() <= gate);
        assert_eq!(metrics.in_flight_bytes(), 0);
    }
}

#[test]
fn large_and_small_roots_can_hold_workspaces_concurrently() {
    use std::{sync::mpsc::sync_channel, time::Duration};
    let mut p = pack_start();
    header(3, 700, &mut p);
    compressed(&[0; 700], &mut p);
    header(3, 16, &mut p);
    compressed(&[0; 16], &mut p);
    let p = finish(p, 2);
    let metrics = ResolveMetrics::default();
    let (big, big_started) = sync_channel(1);
    let (small, small_started) = sync_channel(1);
    let (big_started, small_started) = (Mutex::new(big_started), Mutex::new(small_started));
    resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        2,
        ResolveLimits::default().with_max_in_flight_bytes(1024),
        CancelFlag::never(),
        &|o| {
            let (send, receive) = if o.body.len() == 700 {
                (&big, &small_started)
            } else {
                (&small, &big_started)
            };
            send.send(()).expect("signal active visitor");
            receive
                .lock()
                .expect("lock visitor signal")
                .recv_timeout(Duration::from_secs(2))
        },
        &metrics,
    )
    .expect("large and small visitors must overlap");
    assert_eq!(metrics.peak_in_flight_bytes(), 716);
}

#[test]
fn resolve_ops_counts_discovery_inflate_apply_and_replay() {
    for threads in [1, 2, 16] {
        let p = chains(1, 2, 32, true);
        for (live, expected) in [(1024, 14), (0, 18)] {
            let metrics = ResolveMetrics::default();
            let limits = ResolveLimits::default()
                .with_max_live_base_bytes(live)
                .with_max_resolve_ops(expected);
            resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                limits,
                CancelFlag::never(),
                &|_| Ok::<_, ()>(()),
                &metrics,
            )
            .expect("exact operation budget");
            assert_eq!(metrics.resolve_ops(), expected);
            let metrics = ResolveMetrics::default();
            let e = resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                limits.with_max_resolve_ops(expected - 1),
                CancelFlag::never(),
                &|_| Ok::<_, ()>(()),
                &metrics,
            )
            .expect_err("next op refused");
            assert!(
                matches!(e, ResolveError::ResolveOps { limit, attempted } if limit == expected - 1 && attempted == expected)
            );
            assert_eq!(metrics.resolve_ops(), expected - 1);
            assert_eq!(metrics.in_flight_bytes(), 0);
            assert_eq!(metrics.live_base_bytes(), 0);
            println!(
                "resolve ops: live={live}, exact successful count={expected}; budget={} refused attempted={expected}",
                expected - 1
            );
        }
        let metrics = ResolveMetrics::default();
        let calls = AtomicUsize::new(0);
        let e = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            threads,
            ResolveLimits::default().with_max_resolve_ops(2),
            CancelFlag::never(),
            &|_| {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
            &metrics,
        )
        .expect_err("discovery spends budget too");
        assert!(matches!(
            e,
            ResolveError::ResolveOps {
                limit: 2,
                attempted: 3
            }
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let metrics = ResolveMetrics::default();
        let p = chains(16, 2, 32, false);
        let e = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            threads,
            ResolveLimits::default().with_max_resolve_ops(120),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        )
        .expect_err("all workers share one op ceiling");
        assert!(matches!(
            e,
            ResolveError::ResolveOps {
                limit: 120,
                attempted: 121
            }
        ));
        assert_eq!(metrics.resolve_ops(), 120);
        assert_eq!(metrics.in_flight_bytes(), 0);
        assert_eq!(metrics.live_base_bytes(), 0);
        println!("resolve ops: 16 roots share cap=120, attempted=121");
    }
}

#[test]
fn million_tiny_leaves_stop_at_resolve_op_budget() {
    const LEAVES: usize = 1_000_000;
    // Disable retention so stealing cannot free the one-byte root and admit
    // a deep ancestor instead. Each depth-50 leaf must replay its ancestors.
    let mut p = pack_start();
    header(3, 1, &mut p);
    compressed(&[0], &mut p);
    let mut parent = 12;
    for level in 1..=49 {
        parent = append_delta(&mut p, parent, 1, level);
    }
    let mut encoded = Vec::new();
    compressed(&[1, 1, 1, 99], &mut encoded);
    for _ in 0..LEAVES {
        let at = p.len();
        header(6, 4, &mut p);
        ofs(at - parent, &mut p);
        p.extend_from_slice(&encoded);
    }
    append_delta(&mut p, 12, 1, 128);
    let objects = LEAVES + 51;
    let p = finish(p, objects as u32);
    let limit = objects as u64 + 10_000;
    for threads in [1, 2, 16] {
        let metrics = ResolveMetrics::default();
        let calls = AtomicUsize::new(0);
        let cancel = AtomicCancel::new();
        let done = (Mutex::new(false), std::sync::Condvar::new());
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let guard = done.0.lock().expect("watchdog");
                let (finished, timeout) = done
                    .1
                    .wait_timeout_while(guard, std::time::Duration::from_secs(30), |v| !*v)
                    .expect("watchdog wait");
                if timeout.timed_out() && !*finished {
                    cancel.cancel();
                }
            });
            let result = resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                ResolveLimits::default()
                    .with_max_live_base_bytes(0)
                    .with_max_resolve_ops(limit),
                CancelFlag::new(&cancel),
                &|_| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, ()>(())
                },
                &metrics,
            );
            *done.0.lock().expect("finish") = true;
            done.1.notify_one();
            result
        });
        println!(
            "tiny replay: pack={} bytes, objects={objects}, ops={}, limit={limit}, visits={}",
            p.len(),
            metrics.resolve_ops(),
            calls.load(Ordering::Relaxed)
        );
        assert!(
            matches!(result, Err(ResolveError::ResolveOps { limit: n, attempted }) if n == limit && attempted == limit + 1),
            "operation budget must fire during replay: {result:?}"
        );
        assert_eq!(metrics.resolve_ops(), limit);
        assert_eq!(metrics.in_flight_bytes(), 0);
        assert_eq!(metrics.live_base_bytes(), 0);
        assert!(
            !cancel.is_cancelled(),
            "op refusal changed caller cancellation"
        );
        assert!(
            calls.load(Ordering::Relaxed) < 1000,
            "must stop before walking the million leaves"
        );
    }
}

#[test]
fn declared_count_preallocation_is_capped_before_parsing() {
    #[cfg(target_os = "linux")]
    if !memory_child("declared_count_preallocation_is_capped_before_parsing") {
        return;
    }
    let mut p = pack_start();
    // Enough bytes for the existing conservative count/length test, but no real
    // entries: parsing fails immediately after bounded initial reservation.
    p.resize(12 + 9_000_000, 0);
    let p = finish(p, 1_000_000);
    #[cfg(target_os = "linux")]
    let before = status_bytes("VmPeak:");
    let e = error(&p, ResolveLimits::unlimited());
    #[cfg(target_os = "linux")]
    {
        let growth = status_bytes("VmPeak:").saturating_sub(before);
        println!("declared count: virtual peak growth={growth}, bound=8388608");
        assert!(
            growth < 8 * 1024 * 1024,
            "reservation followed unparsed header count"
        );
    }
    assert!(e.contains("pack object type"), "{e}");
}

#[test]
fn lying_maximum_object_count_over_one_kib_has_bounded_allocation() {
    #[cfg(target_os = "linux")]
    if !memory_child("lying_maximum_object_count_over_one_kib_has_bounded_allocation") {
        return;
    }
    // PACK's count is u32: 2^32 - 1 is its largest representable claim.
    let mut p = pack_start();
    p.resize(1024 - 20, 0);
    let p = finish(p, u32::MAX);
    for limits in [
        ResolveLimits::unlimited(),
        ResolveLimits::default().with_max_objects(usize::MAX),
    ] {
        let metrics = ResolveMetrics::default();
        #[cfg(target_os = "linux")]
        let before = status_bytes("VmPeak:");
        let result = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            16,
            limits,
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
            &metrics,
        );
        assert!(result.is_err());
        println!(
            "lying count: preallocated={} bytes, ceiling=8388608",
            metrics.peak_metadata_bytes()
        );
        assert!(metrics.peak_metadata_bytes() <= 8 * 1024 * 1024);
        assert!(
            metrics.peak_metadata_bytes() <= 16 * 1024,
            "reservation must follow the one-KiB input, not just a fixed count cap"
        );
        #[cfg(target_os = "linux")]
        assert!(status_bytes("VmPeak:").saturating_sub(before) <= 8 * 1024 * 1024);
    }
}

fn typed_budget(limits: ResolveLimits, kind: sley_core::ResourceLimitKind) {
    let p = chains(1, 1, 32, false);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        limits,
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    )
    .expect_err("typed limit");
    assert!(
        matches!(e, ResolveError::Pack(GitError::ResourceLimit { kind: actual, limit, attempted }) if actual == kind && attempted > limit),
        "wrong budget variant: {e:?}"
    );
    println!("typed budget: {kind:?}");
}
#[test]
fn object_count_budget_is_typed() {
    typed_budget(
        ResolveLimits::default().with_max_objects(1),
        sley_core::ResourceLimitKind::ResolveObjects,
    );
}
#[test]
fn object_bytes_budget_is_typed() {
    typed_budget(
        ResolveLimits::default().with_max_object_bytes(31),
        sley_core::ResourceLimitKind::ResolveObjectBytes,
    );
}
#[test]
fn decoded_bytes_budget_is_typed() {
    typed_budget(
        ResolveLimits::default().with_max_total_decoded(31),
        sley_core::ResourceLimitKind::ResolveTotalDecoded,
    );
}
#[test]
fn workspace_fit_budget_is_typed() {
    typed_budget(
        ResolveLimits::default().with_max_in_flight_bytes(1),
        sley_core::ResourceLimitKind::ResolveInFlight,
    );
}

#[test]
fn trusted_errors_leave_process_interrupt_clear() {
    let mut thin = pack_start();
    header(7, 4, &mut thin);
    thin.extend([42; 20]);
    compressed(&[1, 1, 1, b'x'], &mut thin);
    let mut corrupt = chains(1, 0, 32, false);
    corrupt[15] ^= 1;
    // A delta that writes past its declared result fails inside a worker,
    // where the resolver's internal stop is raised.
    let mut overrun = pack_start();
    header(3, 4, &mut overrun);
    compressed(b"abcd", &mut overrun);
    let at = overrun.len();
    header(6, 4, &mut overrun);
    ofs(at - 12, &mut overrun);
    compressed(&[4, 1, 0x90, 4], &mut overrun);
    let worker = finish(overrun, 2);
    for p in [corrupt, chains(1, 51, 32, false), finish(thin, 1), worker] {
        let cancel = AtomicCancel::new();
        PackIndex::write_v2_for_pack_with_options(
            &p,
            ObjectFormat::Sha1,
            |_| Ok(None),
            PackIndexOptions::default().with_threads(16),
            CancelFlag::new(&cancel),
            |_| {},
        )
        .expect_err("corrupt trusted pack");
        assert!(
            !cancel.is_cancelled(),
            "trusted pack error changed process-wide interrupt flag"
        );
        resolve_pack(
            &p,
            ObjectFormat::Sha1,
            16,
            ResolveLimits::default(),
            CancelFlag::new(&cancel),
            &|_| Ok::<_, ()>(()),
        )
        .expect_err("untrusted pack also fails");
        assert!(
            !cancel.is_cancelled(),
            "pack error set the caller's cancel flag"
        );
    }
    println!("trusted and bounded errors preserve the caller's interrupt flag");
}

#[test]
fn finite_limits_cannot_enter_unaccounted_trusted_discovery() {
    let p = chains(1, 1, 32, false);
    let unlimited = ResolveLimits::unlimited();
    for limits in [
        ResolveLimits::default(),
        unlimited.with_max_objects(usize::MAX - 1),
        unlimited.with_max_object_bytes(u64::MAX - 1),
        unlimited.with_max_total_decoded(u64::MAX - 1),
        unlimited.with_max_live_base_bytes(0),
        unlimited.with_max_in_flight_bytes(usize::MAX - 1),
        unlimited.with_max_resolve_ops(u64::MAX - 1),
    ] {
        for threads in [0, 1, 2, 16] {
            let metrics = ResolveMetrics::default();
            resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                limits,
                CancelFlag::never(),
                &|_| Ok::<_, ()>(()),
                &metrics,
            )
            .expect("finite policy");
            assert!(
                metrics.resolve_ops() >= 5,
                "finite policy bypassed operation accounting"
            );
            assert!(
                metrics.peak_in_flight_bytes() > 0,
                "finite policy bypassed workspace accounting"
            );
        }
    }
    for options in [
        PackIndexOptions::default(),
        PackIndexOptions::new(sley_pack::PackReadLimits::default()),
    ] {
        for threads in [0, 1, 16] {
            for options in [
                options
                    .with_threads(threads)
                    .with_resolve_limits(ResolveLimits::default().with_max_total_decoded(1)),
                options
                    .with_resolve_limits(ResolveLimits::default().with_max_total_decoded(1))
                    .with_threads(threads),
            ] {
                let e = PackIndex::write_v2_for_pack_with_options(
                    &p,
                    ObjectFormat::Sha1,
                    |_| Ok(None),
                    options,
                    CancelFlag::never(),
                    |_| {},
                )
                .expect_err("builder retains finite policy");
                assert!(matches!(
                    e,
                    GitError::ResourceLimit {
                        kind: sley_core::ResourceLimitKind::ResolveTotalDecoded,
                        ..
                    }
                ));
                assert!(matches!(
                    PackFile::parse_with_options(&p, ObjectFormat::Sha1, options),
                    Err(GitError::ResourceLimit {
                        kind: sley_core::ResourceLimitKind::ResolveTotalDecoded,
                        ..
                    })
                ));
            }
        }
    }
    let metrics = ResolveMetrics::default();
    resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        16,
        unlimited,
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect("explicit unlimited visitor policy");
    assert_eq!(metrics.resolve_ops(), 5);
    assert_eq!(
        metrics.decoded_bytes(),
        3 * 32 + 2 * delta(32, 0).len() as u64
    );
    println!(
        "policy isolation: each finite field, both builder orders and unlimited visitor accounting"
    );
}

#[test]
fn million_objects_fit_metadata_coefficient() {
    #[cfg(target_os = "linux")]
    if !memory_child("million_objects_fit_metadata_coefficient") {
        return;
    }
    const COEFFICIENT: usize = 256;
    let count = std::env::var("SLEY_RESOLVE_METADATA_OBJECTS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| [1_000_000, 4_000_000].contains(n))
        .unwrap_or(1_000_000);
    let mut encoded = vec![0x30];
    compressed(&[], &mut encoded);
    let mut p = pack_start();
    p.reserve_exact(encoded.len() * count + 20);
    for _ in 0..count {
        p.extend(&encoded);
    }
    let p = finish(p, count as u32);
    #[cfg(target_os = "linux")]
    let before = status_bytes("VmRSS:");
    let metrics = ResolveMetrics::default();
    let built = resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect("million-object metadata");
    let accounted = metrics.peak_metadata_bytes();
    println!(
        "metadata: objects={count}, accounted={accounted}, bytes/object={:.3}, coefficient={COEFFICIENT}",
        accounted as f64 / count as f64
    );
    assert!(
        accounted <= COEFFICIENT * count,
        "per-object metadata exceeded coefficient"
    );
    assert_eq!(built.entries.len(), count);
    #[cfg(target_os = "linux")]
    {
        let peak = peak_bytes();
        let growth = peak.saturating_sub(before);
        // Input is allocated before baseline; 64 MiB covers thread/zlib state,
        // allocator slack, test runner and fixed index/header allocations.
        println!(
            "metadata RSS: baseline={before}, peak={peak}, growth={growth}, bytes/object={:.3}, fixed slack=67108864",
            growth as f64 / count as f64
        );
        assert!(
            growth <= COEFFICIENT * count + 64 * 1024 * 1024,
            "metadata RSS exceeded coefficient plus slack"
        );
    }
}

#[test]
fn legacy_operation_budget_remains_typed() {
    let p = chains(1, 1, 32, false);
    let options = PackIndexOptions::default()
        .with_resolve_limits(ResolveLimits::default().with_max_resolve_ops(1));
    for e in [
        PackIndex::write_v2_for_pack_with_options(
            &p,
            ObjectFormat::Sha1,
            |_| Ok(None),
            options,
            CancelFlag::never(),
            |_| {},
        )
        .expect_err("index ops cap"),
        PackFile::parse_with_options(&p, ObjectFormat::Sha1, options).expect_err("parse ops cap"),
    ] {
        assert!(matches!(
            e,
            GitError::ResourceLimit {
                kind: sley_core::ResourceLimitKind::ResolveOps,
                limit: 1,
                attempted: 2
            }
        ));
    }
    println!("legacy budget: index and parse preserve typed resolve_ops (limit=1, attempted=2)");
}

#[test]
fn ref_slots_are_in_metadata_accounting() {
    const N: usize = 32_768;
    let mut p = pack_start();
    for n in 0..N {
        header(7, 4, &mut p);
        let mut oid = [0; 20];
        oid[..8].copy_from_slice(&(n as u64).to_be_bytes());
        p.extend(oid);
        compressed(&[1, 1, 1, b'x'], &mut p);
    }
    let p = finish(p, N as u32);
    let metrics = ResolveMetrics::default();
    resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect_err("external bases");
    let bytes = metrics.peak_metadata_bytes();
    println!(
        "REF metadata: count={N}, accounted={bytes}, bytes/object={:.3}",
        bytes as f64 / N as f64
    );
    // Includes descriptor/output/child vectors, sorted REF slots and lists and
    // grouping input, including capacity overlap. Bounded resolution takes no
    // pending-base snapshot: it never looks bases up.
    assert!((200 * N..=300 * N).contains(&bytes));
}

#[cfg(feature = "fetch-profile")]
#[test]
fn trusted_index_restores_inflate_and_delta_profile_spans() {
    use sley_core::fetch_profile::{Stage, snapshot};
    // The process-global profiler must be isolated from other parallel tests.
    if std::env::var_os("SLEY_RESOLVE_PROFILE_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([
                "--exact",
                "trusted_index_restores_inflate_and_delta_profile_spans",
                "--nocapture",
            ])
            .env("SLEY_RESOLVE_PROFILE_CHILD", "1")
            .output()
            .expect("profile child");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    let p = chains(16, 2, 4096, false);
    let before = snapshot();
    PackIndex::write_v2_for_pack_with_options(
        &p,
        ObjectFormat::Sha1,
        |_| Ok(None),
        PackIndexOptions::default().with_threads(16),
        CancelFlag::never(),
        |_| {},
    )
    .expect("profiled index");
    let after = snapshot();
    for stage in [Stage::Inflate, Stage::DeltaResolution] {
        assert!(
            after.stages[stage as usize].duration > before.stages[stage as usize].duration,
            "missing profile stage {stage:?}"
        );
    }
    assert_eq!(
        after.stages[Stage::DeltaResolution as usize].count
            - before.stages[Stage::DeltaResolution as usize].count,
        32
    );
    let p = chains(1, 2, 32, true);
    let before = snapshot();
    let metrics = ResolveMetrics::default();
    resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default().with_max_live_base_bytes(0),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect("profiled replay");
    let after = snapshot();
    assert_eq!(metrics.resolve_ops(), 18, "sibling replay remains charged");
    assert_eq!(
        after.stages[Stage::DeltaResolution as usize].count
            - before.stages[Stage::DeltaResolution as usize].count,
        4,
        "profile count excludes the two replay applies"
    );
    println!(
        "fetch-profile: Inflate/DeltaResolution spans, count=32; replay fixture count=4, charged ops=18"
    );
}

#[test]
fn trusted_small_packs_keep_intermediate_progress() {
    let p = chains(24, 0, 1, false);
    for threads in [1, 16] {
        for _ in 0..8 {
            let mut samples = Vec::new();
            let built = PackIndex::write_v2_for_pack_with_options(
                &p,
                ObjectFormat::Sha1,
                |_| Ok(None),
                PackIndexOptions::default().with_threads(threads),
                CancelFlag::never(),
                |progress| samples.push(progress),
            )
            .expect("small trusted pack");
            assert_eq!(built.objects.len(), 24);
            assert!(
                samples
                    .iter()
                    .any(|s| s.completed_objects > 0 && s.completed_objects < 24),
                "coalescing lost intermediate object progress"
            );
            assert!(
                samples
                    .windows(2)
                    .all(|w| w[0].completed_objects <= w[1].completed_objects)
            );
            assert_eq!(
                samples.last().expect("progress sample").completed_objects,
                24
            );
        }
    }
    println!("trusted progress: intermediate samples preserved at threads 1/16");
}

#[test]
fn workspace_arithmetic_overflow_stays_a_typed_budget_error() {
    let mut p = pack_start();
    header(3, 0, &mut p);
    compressed(&[], &mut p);
    let mut d = vec![0];
    varint(u64::MAX, &mut d);
    let at = p.len();
    header(6, d.len() as u64, &mut p);
    ofs(at - 12, &mut p);
    compressed(&d, &mut p);
    let p = finish(p, 2);
    let e = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default()
            .with_max_object_bytes(u64::MAX)
            .with_max_total_decoded(u64::MAX),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    )
    .expect_err("unrepresentable workspace");
    let expected = if usize::BITS == 64 {
        sley_core::ResourceLimitKind::ResolveInFlight
    } else {
        sley_core::ResourceLimitKind::ResolveObjectBytes
    };
    assert!(
        matches!(e, ResolveError::Pack(GitError::ResourceLimit { kind, .. }) if kind == expected),
        "untyped workspace refusal: {e:?}"
    );
    println!("workspace overflow: typed {expected:?}, refused before decoding");
}

#[test]
fn one_hot_family_is_stolen_by_multiple_workers() {
    use std::{
        collections::HashSet,
        time::{Duration, Instant},
    };
    let mut p = pack_start();
    let root = p.len();
    header(3, 32, &mut p);
    compressed(&[0; 32], &mut p);
    for branch in 0..64 {
        let mut parent = root;
        for depth in 1..=8 {
            parent = append_delta(&mut p, parent, 32, (branch + depth) as u8);
        }
    }
    let p = finish(p, 513);
    let workers = Mutex::new(HashSet::new());
    let serial_work = std::sync::atomic::AtomicU64::new(0);
    let start = Instant::now();
    let metrics = sley_pack::ResolveMetrics::default();
    let built = sley_pack::resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        4,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|_| {
            workers
                .lock()
                .expect("worker ids")
                .insert(std::thread::current().id());
            let sleeping = Instant::now();
            std::thread::sleep(Duration::from_millis(5));
            serial_work.fetch_add(sleeping.elapsed().as_nanos() as u64, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
        &metrics,
    )
    .expect("hot family resolves");
    let elapsed = start.elapsed();
    let serial = Duration::from_nanos(serial_work.load(Ordering::Relaxed));
    let worker_count = workers.into_inner().expect("worker ids").len();
    eprintln!("hot family: workers={worker_count}, elapsed={elapsed:?}, serial={serial:?}");
    assert_eq!(built.entries.len(), 513);
    assert!(worker_count >= 2, "one family must use multiple workers");
    assert!(
        elapsed.as_secs_f64() < 0.6 * serial.as_secs_f64(),
        "family remained serial: {elapsed:?}"
    );
    assert_eq!(metrics.in_flight_bytes(), 0);
    assert_eq!(metrics.live_base_bytes(), 0);
}

#[test]
fn panicking_visitor_stops_idle_workers_before_watchdog() {
    use std::{
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };
    let p = chains(1, 8, 32, true);
    let cancel = Arc::new(sley_core::AtomicCancel::new());
    let watchdog_cancel = Arc::clone(&cancel);
    let panicked = std::sync::atomic::AtomicBool::new(false);
    let (done, receiver) = mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if receiver.recv_timeout(Duration::from_secs(30)).is_err() {
            watchdog_cancel.cancel();
        }
    });
    let start = Instant::now();
    let metrics = sley_pack::ResolveMetrics::default();
    let result = sley_pack::resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        4,
        ResolveLimits::default(),
        CancelFlag::new(&cancel),
        &|o| {
            if o.depth == 1 {
                panicked.store(true, Ordering::Relaxed);
                panic!("visitor failure");
            }
            Ok::<_, ()>(())
        },
        &metrics,
    );
    let elapsed = start.elapsed();
    let _ = done.send(());
    watchdog.join().expect("watchdog joined");
    eprintln!("panicking visitor returned after {elapsed:?} (watchdog=30s)");
    assert!(matches!(result, Err(ResolveError::Panic)), "{result:?}");
    assert!(
        panicked.load(Ordering::Relaxed),
        "visitor panic must execute"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "workers required watchdog cancellation"
    );
    assert_eq!(metrics.in_flight_bytes(), 0);
    assert_eq!(metrics.live_base_bytes(), 0);
}

#[test]
fn custom_deep_limit_releases_parent_chain_without_recursive_drop() {
    const NAME: &str = "custom_deep_limit_releases_parent_chain_without_recursive_drop";
    if std::env::var_os("SLEY_RESOLVE_DEEP_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", NAME, "--nocapture"])
            .env("SLEY_RESOLVE_DEEP_CHILD", "1")
            .output()
            .expect("deep-chain child");
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success(),
            "deep-chain cleanup failed: {}",
            output.status
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("custom-depth cleanup: objects=60001, flight=0, live=0"),
            "child must execute the selected test"
        );
        return;
    }
    let p = chains(1, 60_000, 1, false);
    let metrics = ResolveMetrics::default();
    let built = resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default()
            .with_max_delta_depth(60_000)
            .with_max_live_base_bytes(1),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
        &metrics,
    )
    .expect("configured deep chain resolves and drops iteratively");
    assert_eq!(built.objects.len(), 60_001);
    assert_eq!(metrics.in_flight_bytes(), 0);
    assert_eq!(metrics.live_base_bytes(), 0);
    println!("custom-depth cleanup: objects=60001, flight=0, live=0");
}

#[test]
fn chain_acceptance_is_independent_of_retention_and_scheduling() {
    let p = chains(16, 50, 4096, false);
    let limits = ResolveLimits::default()
        .with_max_live_base_bytes(3 * 4096)
        .with_max_total_decoded(2 * 16 * (51 * 4096 + 50 * delta(4096, 0).len() as u64))
        .with_max_resolve_ops(16 * (2 + 3 * 50));
    let expected = resolve_pack(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::unlimited(),
        CancelFlag::never(),
        &|_| Ok::<_, ()>(()),
    )
    .expect("reference index")
    .index;
    for threads in [1, 4, 8, 16] {
        for run in 0..20 {
            let metrics = ResolveMetrics::default();
            let built = resolve_pack_with_metrics(
                &p,
                ObjectFormat::Sha1,
                threads,
                limits,
                CancelFlag::never(),
                &|_| Ok::<_, ()>(()),
                &metrics,
            )
            .unwrap_or_else(|e| panic!("threads={threads}, run={run}: {e:?}"));
            assert_eq!(built.index, expected);
            assert_eq!(metrics.resolve_ops(), limits.max_resolve_ops);
            assert!(metrics.peak_live_base_bytes() <= limits.max_live_base_bytes);
            assert!(metrics.peak_in_flight_bytes() <= limits.max_in_flight_bytes);
            assert_eq!(
                (metrics.live_base_bytes(), metrics.in_flight_bytes()),
                (0, 0)
            );
        }
        println!(
            "chain acceptance: threads={threads}, 20/20 accepted, identical idx, gates released"
        );
    }
}

#[test]
fn default_limits_accept_a_chain_with_bodies_over_the_live_gate() {
    let size = ResolveLimits::default().max_live_base_bytes + 1;
    let p = chains(1, 50, size, false);
    let metrics = ResolveMetrics::default();
    let seen = AtomicUsize::new(0);
    let built = resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        16,
        ResolveLimits::default(),
        CancelFlag::never(),
        &|o| {
            assert_eq!(o.body.len(), size);
            seen.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ()>(())
        },
        &metrics,
    )
    .expect("a chain larger than the live cache fits the flight workspace");
    assert_eq!(built.objects.len(), 51);
    assert_eq!(seen.load(Ordering::Relaxed), 51);
    assert_eq!(metrics.resolve_ops(), 152);
    assert_eq!(
        (
            metrics.peak_live_base_bytes(),
            metrics.live_base_bytes(),
            metrics.in_flight_bytes()
        ),
        (0, 0, 0)
    );
    println!("default chain: 51 bodies of {size} bytes, 152 ops, no retained bases");
}

#[test]
fn shallowest_duplicate_wins_even_when_the_deep_copy_publishes_first() {
    for indirect in [false, true] {
        let mut p = chains(1, 50, 1, false);
        p.truncate(p.len() - 20);
        let oid = EncodedObject::new(ObjectType::Blob, vec![50])
            .object_id(ObjectFormat::Sha1)
            .expect("base oid");
        let d = delta(1, 99);
        header(7, d.len() as u64, &mut p);
        p.extend_from_slice(oid.as_bytes());
        compressed(&d, &mut p);
        if indirect {
            let root = EncodedObject::new(ObjectType::Blob, vec![0])
                .object_id(ObjectFormat::Sha1)
                .expect("root oid");
            let d = delta(1, 50);
            header(7, d.len() as u64, &mut p);
            p.extend_from_slice(root.as_bytes());
            compressed(&d, &mut p);
        } else {
            header(3, 1, &mut p);
            compressed(&[50], &mut p);
        }
        let p = finish(p, 53);
        let expected = resolve_pack(
            &p,
            ObjectFormat::Sha1,
            1,
            ResolveLimits::unlimited().with_max_delta_depth(100),
            CancelFlag::never(),
            &|_| Ok::<_, ()>(()),
        )
        .expect("reference")
        .index;
        for threads in [1, 4, 8, 16] {
            for _ in 0..10 {
                let built = resolve_pack(
                    &p,
                    ObjectFormat::Sha1,
                    threads,
                    ResolveLimits::default(),
                    CancelFlag::never(),
                    &|o| {
                        if o.body == [99] {
                            assert_eq!(o.depth, if indirect { 2 } else { 1 });
                        }
                        if o.body == [50] && o.depth == 0 {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Ok::<_, ()>(())
                    },
                )
                .expect("the shallowest duplicate must supply the REF base");
                assert_eq!(built.index, expected);
            }
        }
    }
    println!("duplicate OIDs: whole and REF-produced shallow bases, deterministic depth and idx");
}

#[test]
fn progress_panic_stops_workers_before_the_watchdog() {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{Arc, mpsc},
        time::{Duration, Instant},
    };
    let mut entry = Vec::new();
    header(3, 8 * 1024 * 1024, &mut entry);
    compressed(&vec![0; 8 * 1024 * 1024], &mut entry);
    let mut p = pack_start();
    for _ in 0..512 {
        p.extend_from_slice(&entry);
    }
    let p = finish(p, 512);
    let cancel = Arc::new(AtomicCancel::new());
    let watchdog_cancel = Arc::clone(&cancel);
    let (started, receiver) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if receiver.recv().is_ok() && finished.recv_timeout(Duration::from_secs(5)).is_err() {
            watchdog_cancel.cancel();
        }
    });
    let mut panic_at = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        PackIndex::write_v2_for_pack_with_options(
            &p,
            ObjectFormat::Sha1,
            |_| Ok(None),
            PackIndexOptions::default().with_threads(4),
            CancelFlag::new(&cancel),
            |_| {
                panic_at = Some(Instant::now());
                started.send(()).expect("notify watchdog");
                panic!("progress callback failure");
            },
        )
    }));
    let elapsed = panic_at.expect("callback ran").elapsed();
    let _ = done.send(());
    watchdog.join().expect("join watchdog");
    assert!(result.is_err(), "callback panic propagates");
    assert!(
        !cancel.is_cancelled(),
        "workers required watchdog cancellation"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "coordinator unwind waited for workers: {elapsed:?}"
    );
    println!("progress panic stopped workers in {elapsed:?}; process interrupt remains clear");
}

#[test]
fn duplicate_ref_base_sibling_amplification_spends_the_shared_budget() {
    const SIZE: usize = 65536;
    let mut p = chains(1, 50, SIZE, false);
    p.truncate(p.len() - 20);
    let mut body = vec![0; SIZE];
    body[SIZE - 1] = 50;
    let oid = EncodedObject::new(ObjectType::Blob, body.clone())
        .object_id(ObjectFormat::Sha1)
        .expect("duplicate oid");
    header(3, SIZE as u64, &mut p);
    compressed(&body, &mut p);
    let mut instructions = Vec::new();
    varint(SIZE as u64, &mut instructions);
    varint(0, &mut instructions);
    for _ in 0..32 {
        header(7, instructions.len() as u64, &mut p);
        p.extend_from_slice(oid.as_bytes());
        compressed(&instructions, &mut p);
    }
    let p = finish(p, 84);
    for threads in [1, 4, 16] {
        let metrics = ResolveMetrics::default();
        let visits = AtomicUsize::new(0);
        let limit = 60 * SIZE as u64;
        let error = resolve_pack_with_metrics(
            &p,
            ObjectFormat::Sha1,
            threads,
            ResolveLimits::default()
                .with_max_live_base_bytes(0)
                .with_max_total_decoded(limit),
            CancelFlag::never(),
            &|_| {
                visits.fetch_add(1, Ordering::Relaxed);
                Ok::<_, ()>(())
            },
            &metrics,
        )
        .expect_err("duplicate REF bases cannot bypass sibling replay charges");
        assert!(
            matches!(error, ResolveError::Pack(GitError::ResourceLimit { kind: sley_core::ResourceLimitKind::ResolveTotalDecoded, limit: l, attempted }) if l == limit && attempted > limit),
            "{error:?}"
        );
        assert!(visits.load(Ordering::Relaxed) < 84);
        assert_eq!(
            (metrics.live_base_bytes(), metrics.in_flight_bytes()),
            (0, 0)
        );
        println!(
            "duplicate REF amplification: threads={threads}, {error:?}, visits={}, live=0, flight=0",
            visits.load(Ordering::Relaxed)
        );
    }
}

#[test]
fn maximum_custom_depth_does_not_saturate_and_retry_forever() {
    use std::sync::{Arc, mpsc};
    let p = chains(1, 65536, 1, false);
    let cancel = Arc::new(AtomicCancel::new());
    let watchdog_cancel = Arc::clone(&cancel);
    let (done, receiver) = mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .is_err()
        {
            watchdog_cancel.cancel();
        }
    });
    let metrics = ResolveMetrics::default();
    let result = resolve_pack_with_metrics(
        &p,
        ObjectFormat::Sha1,
        1,
        ResolveLimits::default()
            .with_max_delta_depth(usize::MAX)
            .with_max_live_base_bytes(0),
        CancelFlag::new(&cancel),
        &|_| Ok::<_, ()>(()),
        &metrics,
    );
    let _ = done.send(());
    watchdog.join().expect("watchdog joined");
    assert!(
        matches!(
            result,
            Err(ResolveError::DeltaDepth {
                depth: 65536,
                limit: 65535,
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(
        (metrics.live_base_bytes(), metrics.in_flight_bytes()),
        (0, 0)
    );
    println!("depth 65536 refused before apply; no saturating retry, live=0, flight=0");
}
