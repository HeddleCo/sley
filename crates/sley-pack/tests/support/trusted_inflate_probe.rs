//! Standalone allocator probe for the public trusted index wrapper. Compile
//! with rustc --edition 2024 against the selected cargo build's sley_core,
//! sley_object and sley_pack rlibs (-L dependency=<target>/debug/deps).
//! The probe instruments a System allocation before returning it to the worker.
use sley_core::{AtomicCancel, CancelFlag, GitError, ObjectFormat};
use sley_object::{EncodedObject, ObjectType};
use sley_pack::{PackFile, PackIndex, PackIndexOptions};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

// A unique layout distinguishes the resolver's body from discovery scratch,
// zlib state, index storage, and the fixture writer's allocations.
const SIZE: usize = 131_071;
const CANARY: u8 = 0xa5;
const UNOBSERVED: usize = usize::MAX;
static MODE: AtomicUsize = AtomicUsize::new(0);
static REQUESTS: AtomicUsize = AtomicUsize::new(0);
static BEFORE_DECODER: AtomicUsize = AtomicUsize::new(UNOBSERVED);
static AT_DROP: AtomicUsize = AtomicUsize::new(UNOBSERVED);
static CANCEL: AtomicCancel = AtomicCancel::new();
static PHASE: Mutex<u8> = Mutex::new(0);
static WAKE: Condvar = Condvar::new();
thread_local! {
    static WATCH: Cell<*mut u8> = const { Cell::new(ptr::null_mut()) };
}

struct ProbeAllocator;

#[global_allocator]
static ALLOC: ProbeAllocator = ProbeAllocator;

// The probe initializes the observed allocation. It only reads bytes on the
// owner worker, before its next allocation (zlib state) and when it frees it.
unsafe fn changed(p: *mut u8) -> usize {
    unsafe { std::slice::from_raw_parts(p, SIZE) }
        .iter()
        .filter(|&&b| b != CANARY)
        .count()
}

unsafe impl GlobalAlloc for ProbeAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = WATCH.try_with(|watch| {
            let p = watch.get();
            if !p.is_null() && BEFORE_DECODER.load(SeqCst) == UNOBSERVED {
                BEFORE_DECODER.store(unsafe { changed(p) }, SeqCst);
            }
        });
        let p = unsafe { System.alloc(layout) };
        let mode = MODE.load(SeqCst);
        if !p.is_null()
            && mode != 0
            && layout.size() == SIZE
            && layout.align() == 1
            && REQUESTS.fetch_add(1, SeqCst) == 0
        {
            unsafe { p.write_bytes(CANARY, SIZE) };
            if WATCH.try_with(|watch| watch.set(p)).is_err() {
                std::process::abort();
            }
            if mode == 2 {
                let mut phase = PHASE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                CANCEL.cancel();
                *phase = 1;
                WAKE.notify_one();
                let (phase, _) = WAKE
                    .wait_timeout_while(phase, Duration::from_secs(10), |phase| *phase != 2)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *phase != 2 {
                    std::process::abort();
                }
            }
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        let _ = WATCH.try_with(|watch| {
            if watch.get() == p {
                AT_DROP.store(unsafe { changed(p) }, SeqCst);
                watch.set(ptr::null_mut());
            }
        });
        unsafe { System.dealloc(p, layout) };
    }
}

fn index_probe(pack: &[u8], mode: usize) -> (Result<(), GitError>, usize, usize, usize) {
    REQUESTS.store(0, SeqCst);
    BEFORE_DECODER.store(UNOBSERVED, SeqCst);
    AT_DROP.store(UNOBSERVED, SeqCst);
    MODE.store(mode, SeqCst);
    let mut first_progress = true;
    let result = PackIndex::write_v2_for_pack_with_options(
        pack,
        ObjectFormat::Sha1,
        |_| panic!("a whole object has no external base"),
        PackIndexOptions::default().with_threads(1),
        CancelFlag::new(&CANCEL),
        |_| {
            if mode == 2 {
                let mut phase = PHASE.lock().unwrap();
                if first_progress {
                    let (phase, _) = WAKE
                        .wait_timeout_while(phase, Duration::from_secs(10), |phase| *phase != 1)
                        .unwrap();
                    let observed = *phase;
                    drop(phase);
                    assert_eq!(observed, 1, "worker never reserved its output");
                    first_progress = false;
                    // The coordinator records the caller's cancel as its own
                    // stop between this callback and the next one.
                } else {
                    *phase = 2;
                    WAKE.notify_one();
                }
            }
        },
    );
    MODE.store(0, SeqCst);
    (
        result.map(|_| ()),
        REQUESTS.load(SeqCst),
        BEFORE_DECODER.load(SeqCst),
        AT_DROP.load(SeqCst),
    )
}

fn main() {
    let output_path = std::env::args_os()
        .nth(1)
        .expect("output path for byte comparison");
    let body = EncodedObject::new(ObjectType::Blob, vec![0x6d; SIZE]);
    let whole = PackFile::write_undeltified_sha1(&[body.clone()]).expect("write probe pack");

    let cancelled = index_probe(&whole.pack, 2);
    CANCEL.clear();
    let success = index_probe(&whole.pack, 1);
    println!("cancelled trusted worker: {cancelled:?}");
    println!("successful trusted worker: {success:?}");
    assert_eq!(
        cancelled,
        (Err(GitError::Cancelled), 1, 0, 0),
        "trusted worker wrote after stop (result, reservations, bytes changed before decoder and at free)"
    );
    assert_eq!(
        success,
        (Ok(()), 1, 0, SIZE),
        "trusted worker pre-filled its output (result, reservations, bytes changed before decoder and at free)"
    );

    let mut out = std::fs::File::create(output_path).expect("open output dump");
    let thin_base = body.object_id(ObjectFormat::Sha1).expect("thin base OID");
    let mut target = body.clone();
    target.body[SIZE - 1] = 0x7d;
    let thin = PackFile::write_thin(
        &[target],
        ObjectFormat::Sha1,
        [(thin_base, body.clone())].into(),
    )
    .expect("write thin pack");
    assert_eq!(thin.delta_count, 1);
    for (pack, format) in [
        (whole.pack.as_slice(), ObjectFormat::Sha1),
        (
            include_bytes!("../fixtures/resolved/sha1.pack").as_slice(),
            ObjectFormat::Sha1,
        ),
        (
            include_bytes!("../fixtures/resolved/sha256.pack").as_slice(),
            ObjectFormat::Sha256,
        ),
        (thin.pack.as_slice(), ObjectFormat::Sha1),
    ] {
        for threads in [1, 2, 16] {
            let built = PackIndex::write_v2_for_pack_with_options(
                pack,
                format,
                |oid| Ok((*oid == thin_base).then(|| body.clone())),
                PackIndexOptions::default().with_threads(threads),
                CancelFlag::never(),
                |_| {},
            )
            .expect("trusted index");
            out.write_all(&built.index).expect("write index bytes");
        }
        let parsed = PackFile::parse_thin(pack, format, |oid| {
            Ok((*oid == thin_base).then(|| body.clone()))
        })
        .expect("trusted parse");
        for entry in parsed.entries {
            writeln!(out, "{:?} {:?}", entry.entry, entry.object.object_type)
                .expect("write metadata");
            out.write_all(&entry.object.body).expect("write body bytes");
        }
    }
    println!(
        "trusted byte comparison: 4 packs, 3 index thread counts, plus parsed entries and bodies"
    );
}
