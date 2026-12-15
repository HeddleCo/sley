use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use sley_bench::{
    BenchFixture, FIXTURE_OBJECT_COUNT, PackInstallTarget, create_fixture,
    create_pack_install_target, run_sley,
};
use sley_odb::{FileObjectDatabase, ObjectReader};
use sley_pack::{PackFile, PackWriteOptions};
use std::cell::LazyCell;
use std::fs;
use std::hint::black_box;
use std::io::Write;
use std::sync::OnceLock;

const BATCH_CHECK: [&str; 2] = ["cat-file", "--batch-check"];
const BATCH_CONTENT: [&str; 2] = ["cat-file", "--batch"];

fn fixture() -> &'static BenchFixture {
    static FIXTURE: OnceLock<BenchFixture> = OnceLock::new();
    FIXTURE.get_or_init(|| match create_fixture() {
        Ok(fixture) => fixture,
        Err(err) => panic!("benchmark fixture setup failed: {err}"),
    })
}

fn cat_file_p_single(c: &mut Criterion) {
    let fixture = fixture();
    let oid = fixture.sample_oid.to_hex();

    let mut group = c.benchmark_group("cat_file_p_single_packed");
    group.bench_function("sley_cli", |b| {
        b.iter(|| {
            let output = run_sley(&fixture.repo_root, &["cat-file", "-p", oid.as_str()], &[]);
            match output {
                Ok(body) => black_box(body),
                Err(err) => panic!("sley cat-file -p failed: {err}"),
            }
        });
    });

    group.bench_function("odb_read_object", |b| {
        let db = fixture.database();
        let oid = fixture.sample_oid.clone();
        b.iter(|| match db.read_object(black_box(&oid)) {
            Ok(object) => black_box(object.body.len()),
            Err(err) => panic!("read_object failed: {err}"),
        });
    });
    group.finish();
}

fn cat_file_batch_check(c: &mut Criterion) {
    let fixture = fixture();
    let mut group = c.benchmark_group("cat_file_batch_check");

    for count in [100usize, FIXTURE_OBJECT_COUNT] {
        let input = fixture.batch_input(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("sley_cli", count), &input, |b, input| {
            b.iter(|| {
                let output = run_sley(&fixture.repo_root, &BATCH_CHECK, input);
                match output {
                    Ok(body) => black_box(body.len()),
                    Err(err) => panic!("sley cat-file --batch-check failed: {err}"),
                }
            });
        });
    }

    group.finish();
}

fn cat_file_batch_with_content(c: &mut Criterion) {
    let fixture = fixture();
    let mut group = c.benchmark_group("cat_file_batch");

    for count in [100usize, FIXTURE_OBJECT_COUNT] {
        let input = fixture.batch_input(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("sley_cli", count), &input, |b, input| {
            b.iter(|| {
                let output = run_sley(&fixture.repo_root, &BATCH_CONTENT, input);
                match output {
                    Ok(body) => black_box(body.len()),
                    Err(err) => panic!("sley cat-file --batch failed: {err}"),
                }
            });
        });
    }

    group.finish();
}

fn setup_alternates() -> (PackInstallTarget, Vec<u8>) {
    const ALTERNATE_COUNT: usize = 3;

    let source = fixture();
    let target = create_pack_install_target().expect("empty alternates repository");
    let input = source.batch_input(FIXTURE_OBJECT_COUNT);

    let mut missing = Vec::new();
    let mut headers = Vec::new();
    let mut contents = Vec::new();
    let db = source.database();
    let mut shares = std::array::from_fn::<_, ALTERNATE_COUNT, _>(|_| Vec::new());
    for (index, oid) in source.object_ids.iter().enumerate() {
        writeln!(missing, "{oid} missing").expect("format missing object");
        let object = db.read_object(oid).expect("read source object");
        let header = format!("{oid} blob {}\n", object.body.len());
        headers.extend_from_slice(header.as_bytes());
        contents.extend_from_slice(header.as_bytes());
        contents.extend_from_slice(&object.body);
        contents.push(b'\n');
        shares[index % ALTERNATE_COUNT].push((oid, object, header));
    }

    // Prove that every requested object is missing before installing the link.
    assert!(
        run_sley(&target.repo_root, &BATCH_CHECK, &input).expect("check empty repository")
            == missing,
        "objects were visible before installing the alternates"
    );

    let info = target.git_dir.join("objects/info");
    fs::create_dir(&info).expect("create objects/info");
    let mut links = Vec::new();
    for share in shares {
        assert!(!share.is_empty(), "empty alternate share");
        let alternate = create_pack_install_target().expect("empty alternate store");
        let mut share_input = Vec::new();
        let mut share_headers = Vec::new();
        let objects = share
            .into_iter()
            .map(|(oid, object, header)| {
                writeln!(share_input, "{oid}").expect("format alternate request");
                share_headers.extend_from_slice(header.as_bytes());
                object
            })
            .collect::<Vec<_>>();
        let pack = PackFile::write_packed_with_options(
            &objects,
            alternate.format,
            &PackWriteOptions::new().with_window(50),
        )
        .expect("pack alternate share");
        FileObjectDatabase::from_git_dir(&alternate.git_dir, alternate.format)
            .install_pack(&pack)
            .expect("install alternate pack");
        assert!(
            run_sley(&alternate.repo_root, &BATCH_CHECK, &share_input)
                .expect("check alternate store")
                == share_headers,
            "alternate store did not contain its share"
        );

        let object_dir = alternate.git_dir.join("objects");
        links.extend_from_slice(object_dir.as_os_str().as_encoded_bytes());
        links.push(b'\n');
    }
    fs::write(info.join("alternates"), links).expect("write alternate object directories");

    for (args, expected) in [(BATCH_CHECK, headers), (BATCH_CONTENT, contents)] {
        assert!(
            run_sley(&target.repo_root, &args, &input).expect("read through alternate") == expected,
            "unexpected {} output through the alternate",
            args[1]
        );
    }
    (target, input)
}

fn cat_file_alternates(c: &mut Criterion) {
    let fixture = LazyCell::new(setup_alternates);
    let mut group = c.benchmark_group("cat_file_alternates");
    group.throughput(Throughput::Elements(FIXTURE_OBJECT_COUNT as u64));
    for (name, args) in [
        ("sley_cli_batch_check", BATCH_CHECK),
        ("sley_cli_batch", BATCH_CONTENT),
    ] {
        group.bench_function(name, |b| {
            let (target, input) = &*fixture;
            b.iter(|| {
                let output = run_sley(&target.repo_root, &args, input).expect("read alternate");
                black_box(output.len())
            });
        });
    }
    group.finish();
}

fn odb_read_header_vs_read_object(c: &mut Criterion) {
    let fixture = fixture();
    let db = fixture.database();
    let mut group = c.benchmark_group("odb_read_header_vs_read_object");

    for count in [100usize, FIXTURE_OBJECT_COUNT] {
        let oids = fixture.object_ids[..count].to_vec();
        group.throughput(Throughput::Elements(count as u64));

        group.bench_with_input(
            BenchmarkId::new("read_object_header", count),
            &oids,
            |b, oids| {
                b.iter(|| {
                    let mut total = 0u64;
                    for oid in oids {
                        match db.read_object_header(black_box(oid)) {
                            Ok(Some((_, size))) => total = total.wrapping_add(size),
                            Ok(None) => panic!("missing object {oid}"),
                            Err(err) => panic!("read_object_header failed: {err}"),
                        }
                    }
                    black_box(total)
                });
            },
        );

        group.bench_with_input(BenchmarkId::new("read_object", count), &oids, |b, oids| {
            b.iter(|| {
                let mut total = 0u64;
                for oid in oids {
                    match db.read_object(black_box(oid)) {
                        Ok(object) => total = total.wrapping_add(object.body.len() as u64),
                        Err(err) => panic!("read_object failed: {err}"),
                    }
                }
                black_box(total)
            });
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    cat_file_p_single,
    cat_file_batch_check,
    cat_file_batch_with_content,
    cat_file_alternates,
    odb_read_header_vs_read_object
);
criterion_main!(benches);
