"""Revert one security guard at a time; require an executed public-API RED.

Run from the root of an isolated git-archive source export using the configured target. Wait for its build lock.
Do not share a checkout with concurrent checks. Originals are restored on failure.
Logs and the result table go under the supplied scratch directory.
"""
from pathlib import Path
import json
import os
import subprocess
import sys
import time
import tempfile

scratch = Path(sys.argv[1] if len(sys.argv) > 1 else tempfile.mkdtemp(prefix='resolve-proofs-'))
scratch.mkdir(parents=True, exist_ok=True)
rp = Path('crates/sley-pack/src/resolved.rs')
pp = Path('crates/sley-pack/src/parallel_index.rs')
lp = Path('crates/sley-pack/src/limits.rs')
cp = Path('crates/sley-core/src/lib.rs')
dp = Path('crates/sley-pack/src/read.rs')
original = {p: p.read_text() for p in (rp, pp, lp, cp, dp)}
env = os.environ.copy()
env['RUSTUP_TOOLCHAIN'] = 'stable'
probes = []
def add(name, test, path, mutate, features=None):
    probes.append((name, test, path, mutate, features))
def region(s, begin, end, mutate):
    a = s.index(begin); b = s.index(end, a)
    return s[:a] + mutate(s[a:b]) + s[b:]
def gate_off(s):
    return s.replace('.filter(|next| *next <= self.limits.max_in_flight_bytes)', '')
add('deprecated-atomic', 'real_packs_match_original_indexes_and_visit_once_with_reproducible_instructions', rp, lambda s: region(s, '    fn retain<', '    fn replay<', lambda b: b.replace('.try_update(', '.fetch_update(')))
add('trusted-default-policy', 'trusted_legacy_defaults_remain_unlimited_and_explicit_caps_apply', pp, lambda s: s.replace('resolve_limits: None', 'resolve_limits: Some(ResolveLimits::default())'))
small_limit = 'ResolveLimits { max_total_decoded: 128, ..ResolveLimits::default() }'
add('legacy-index-route', 'trusted_legacy_defaults_remain_unlimited_and_explicit_caps_apply', pp, lambda s: region(s, 'pub(crate) fn build_parallel_index', 'pub(crate) fn parse_parallel_pack', lambda b: b.replace('options.resolve_limits(),', small_limit + ',').replace('options.trusted(),', 'false,')))
add('legacy-parse-route', 'trusted_legacy_defaults_remain_unlimited_and_explicit_caps_apply', pp, lambda s: region(s, 'pub(crate) fn parse_parallel_pack', 'pub(crate) fn inflate_exact', lambda b: b.replace('let limits = options.resolve_limits();', 'let limits = ' + small_limit + ';').replace('options.trusted(),', 'false,')))
add('shared-flight-gates', 'in_flight_gate_serializes_sixteen_roots_and_bounds_peak_memory', rp, gate_off)
add('worker-arena-bound', 'in_flight_gate_serializes_sixteen_roots_and_bounds_peak_memory', rp, lambda s: s.replace('.min(self.worker_limit)', ''))
flight_test = 'flight_reservations_release_after_errors_and_parked_waiters_observe_cancel'
add('flight-lease-lifetime', 'in_flight_gate_serializes_sixteen_roots_and_bounds_peak_memory', rp, lambda s: s.replace('let flight = self.flight(self.admit(self.entries[index].peak)?)?;', 'let flight = self.flight(0)?;'))
add('flight-error-release', flight_test, rp, lambda s: s.replace('            self.used.fetch_sub(self.bytes, AtomicOrdering::AcqRel);\n', ''))
add('delta-stream-workspace', flight_test, rp, lambda s: s.replace('    base.saturating_add(d.header.size)\n', '    base\n'))
add('replay-base-workspace', flight_test, rp, lambda s: s.replace('    base.saturating_add(d.header.size)\n', '    d.header.size\n'))
add('resolve-op-ceiling', 'million_tiny_leaves_stop_at_resolve_op_budget', rp, lambda s: s.replace('.filter(|next| *next <= limit)', '.filter(|_| true)'))
add('discovery-op-charge', 'resolve_ops_counts_discovery_inflate_apply_and_replay', rp, lambda s: s.replace('        resolve_op(metrics, limits.max_resolve_ops)?;', ''))
add('inflate-op-charge', 'resolve_ops_counts_discovery_inflate_apply_and_replay', rp, lambda s: region(s, '    fn inflate(&self,', '    fn apply(&self,', lambda b: b.replace('        self.operation()?;', '')))
add('apply-op-charge', 'resolve_ops_counts_discovery_inflate_apply_and_replay', rp, lambda s: region(s, '    fn apply(&self,', '    fn retain<', lambda b: b.replace('        self.operation()?;', '')))
add('bounded-preallocation', 'declared_count_preallocation_is_capped_before_parsing', lp, lambda s: s.replace('.min(PACK_OBJECT_COUNT_PREALLOC_CAP)', ''))
def thin(s):
    a = s.index('    if count != entries.len() as u64 {'); b = s.index('    cancel.check()?;', a)
    s = s[:a] + s[b:]
    return s.replace('let (oid, object_type, crc32, _) = entry.ok_or_else(|| invalid("unresolved pack entry"))?;', 'let Some((oid, object_type, crc32, _)) = entry else { continue };')
add('thin-completion', 'thin_pack_is_an_unresolved_base_error', rp, thin)
add('caller-verifier-error', 'caller_admission_rejection_is_preserved_without_returning_a_build', rp, lambda s: s.replace('self.fail(ResolveError::Visitor(error));\n            return Err(GitError::Cancelled.into());', 'drop(error);'))
# The byte-derived count bound, typed and checked before descriptors are reserved.
count_check = '    if count as u64 > limit {\n        return Err(budget(ResourceLimitKind::ResolveObjects, limit, count as u64).into());\n    }\n'
count_fetch = '        .fetch_max(allocation(&entries), AtomicOrdering::Relaxed);\n'
add('count-before-metadata', 'physical_count_refusal_is_typed_before_any_metadata', rp, lambda s: s.replace(count_check, '').replace(count_fetch, count_fetch + count_check, 1))
add('physical-count-typing', 'physical_count_refusal_is_typed_before_any_metadata', rp, lambda s: s.replace('budget(ResourceLimitKind::ResolveObjects, limit, count as u64)', 'invalid("too many pack objects")'))
for test in ['object_count_budget_is_typed', 'object_bytes_budget_is_typed', 'decoded_bytes_budget_is_typed', 'workspace_fit_budget_is_typed']:
    add('typed-' + test, test, rp, lambda s: region(s, 'fn budget(', '\nfn invalid(', lambda b: b[:b.index('    GitError::ResourceLimit')] + '    invalid(&format!("{kind}: limit {limit}, attempted {attempted}"))\n}'))
add('legacy-ops-index-typing', 'legacy_operation_budget_remains_typed', rp, lambda s: s.replace('budget(ResourceLimitKind::ResolveOps, limit, attempted)', 'invalid(&format!("resolve_ops {limit} {attempted}"))'))
add('legacy-ops-parse-typing', 'legacy_operation_budget_remains_typed', pp, lambda s: s.replace('.map_err(|e| resolved::into_git_error(e, |e| e))?', '.map_err(|_| GitError::InvalidFormat("untyped budget".into()))?'))
add('trusted-cancel-isolation', 'trusted_errors_leave_process_interrupt_clear', rp, lambda s: s.replace('        self.stop.cancel();', '        self.stop.cancel();\n        if let Some(source) = self.cancel.source() { source.cancel(); }'))
add('limited-fast-path-isolation', 'finite_limits_cannot_enter_unaccounted_trusted_discovery', rp, lambda s: s.replace('self == Self::unlimited()', 'true'))
# Restore the duplicated per-entry output fields; the meter must catch their cost.
def duplicate_metadata(s):
    # Restore the removed per-object index/object copies while preserving the
    # shortest-depth field added since round 7. The capacity meter sees their cost.
    s=s.replace('type Output = (ObjectId, ObjectType, u32, u16);', 'type Output = (ObjectId, ObjectType, u32, u16, Option<(ObjectId, u64, u32)>, Option<(ObjectId, ObjectType, u64, u64)>);')
    s=s.replace('            depth,\n        ));', '            depth,\n            Some((oid, d.offset as u64, crc32fast::hash(&self.pack[d.offset..d.end]))),\n            Some((oid, object_type, body.len() as u64, d.offset as u64)),\n        ));',1)
    s=s.replace('let (oid, ty, _, depth) =', 'let (oid, ty, _, depth, _, _) =').replace('Some((oid, ty, crc, old)) =', 'Some((oid, ty, crc, old, _, _)) =')
    s=s.replace('Some((oid, ty, crc, depth));', 'Some((oid, ty, crc, depth, state.output[i].and_then(|o| o.4), state.output[i].and_then(|o| o.5)));')
    return s.replace('let (oid, object_type, crc32, _) = entry.ok_or_else', 'let (oid, object_type, crc32, _, _, _) = entry.ok_or_else')
add('original-metadata-layout', 'million_objects_fit_metadata_coefficient', rp, duplicate_metadata)
for stage in ['Inflate', 'DeltaResolution']:
    add('profile-' + stage, 'trusted_index_restores_inflate_and_delta_profile_spans', rp, lambda s, stage=stage: s.replace('sley_core::fetch_profile::Stage::' + stage, 'sley_core::fetch_profile::Stage::ObjectStoreWrite'), 'fetch-profile')

def progress_off(s):
    a = s.index('                if *count == initial && next > initial + 1 {')
    b = s.index('                *count = next;', a)
    return s[:a] + s[b:]
add('small-pack-progress', 'trusted_small_packs_keep_intermediate_progress', rp, progress_off)

add('untrusted-speculation', 'embedded_zlib_members_have_linear_discovery_cpu_cost', rp, lambda s: region(s, 'fn discover<E>(', '// Only an explicitly unlimited', lambda b: b.replace('if trusted {', 'if true {')))

add('workspace-overflow-typing', 'workspace_arithmetic_overflow_stays_a_typed_budget_error', rp, lambda s: s.replace('return Err(budget(ResourceLimitKind::ResolveInFlight, limit, bytes));', 'return Err(invalid("workspace overflow"));'))

add('subtree-stealing', 'one_hot_family_is_stolen_by_multiple_workers', rp, lambda s: s.replace('item = pop((worker + other) % workers, true)?\n                                            .map(|node| (node, None));', 'let _ = other; item = None;'))
add('panic-unwind-stop', 'panicking_visitor_stops_idle_workers_before_watchdog', rp, lambda s: s.replace('let _unwind = UnwindStop(|| self.fail(ResolveError::Panic));', 'let _unwind = ();'))
def release_before_base(s):
    return region(s, '    fn child<', '    // Shortest depth', lambda b: b.replace('        parent.release()?;\n', '').replace('        let bytes = self.required(', '        parent.release()?;\n        let bytes = self.required('))
add('dependent-release-order', 'last_dependent_releases_base_before_visiting_child', rp, release_before_base)

# Original hostile-input contracts retained by the scheduler change.
add('shared-live-gate', 'live_base_bound_is_shared_and_replay_stays_within_peak_memory', rp, lambda s: s.replace('.filter(|sum| *sum <= self.limits.max_live_base_bytes)', '.filter(|_| true)'))
for name,test in [('declared-body-bomb','declared_size_bomb_is_refused_before_allocation'), ('declared-result-bomb','delta_result_bomb_and_running_budgets_are_checked_before_visits')]:
    add(name,test,rp,lambda s: region(s,'fn size_check(', 'fn charge_bytes(',lambda b:b.replace('if size > limit {','if false {')))
add('depth-before-apply','depth_51_is_refused_before_visiting_the_deep_object',rp,lambda s:s.replace('if parent.depth as usize >= self.limits.max_delta_depth.min(u16::MAX as usize) {','if false {'))
add('truncated-discovery','truncation_and_trailing_bytes_are_errors',rp,lambda s:s.replace('return Err(invalid("truncated pack zlib stream"));','d.end = d.data + z.total_in() as usize; return Ok(());'))
def cancel_off(s):
    s=s.replace('        self.cancel.check()?;\n        self.stop_flag().check()', '        self.stop_flag().check()')
    return s.replace('                if let Err(error) = self.cancel.check() {\n                    self.fail(error.into());\n                }','')
add('cancel-polls','caller_cancellation_and_visitor_failure_preserve_first_error',rp,cancel_off)
add('replayed-result-work','replayed_delta_result_budget_is_shared_across_workers',rp,lambda s:s.replace('.charge_decoded(plan.result_size, self.limits.max_total_decoded)?;', '.charge_decoded(0, self.limits.max_total_decoded)?;'))
add('compressed-replay-work','low_output_deflate_replay_spends_encoded_work_budget',rp,lambda s:s.replace('(d.end - d.data) as u64,', '0,'))

add('iterative-parent-cleanup', 'custom_deep_limit_releases_parent_chain_without_recursive_drop', rp, lambda s: region(s, '// Custom depth limits may exceed', "impl Node<'_> {", lambda _: ''))

def release_before_apply(s):
    return region(s, '    fn child<', '    // Shortest depth', lambda b: b.replace('        parent.release()?;\n','').replace('        let body = self.apply(index, base.as_ref(), &delta, false)?;', '        parent.release()?;\n        let body = self.apply(index, base.as_ref(), &delta, false)?;'))
add('dependent-release-before-apply', 'last_dependent_releases_base_before_visiting_child', rp, release_before_apply)

add('resource-kind-nonexhaustive', 'ResourceLimitKind', cp, lambda s: s.replace('#[non_exhaustive]\npub enum ResourceLimitKind {', 'pub enum ResourceLimitKind {'), 'core-doc')

# D1: removing only sibling-replay charges must reopen each amplification route.
def uncharged_replay(s):
    def skip(b):
        b=b.replace('        self.operation()?;', '        if !_replay { self.operation()?; }')
        b=b.replace('        if !self.trusted {', '        if !self.trusted && !_replay {')
        return b
    return region(s, '    fn inflate(&self,', '    fn retain<', skip)
for test in ['replay_work_cannot_exceed_the_shared_decoded_budget', 'low_output_deflate_replay_spends_encoded_work_budget', 'replayed_delta_result_budget_is_shared_across_workers', 'million_tiny_leaves_stop_at_resolve_op_budget', 'duplicate_ref_base_sibling_amplification_spends_the_shared_budget']:
    add('D1-' + test, test, rp, uncharged_replay)
add('maximum-depth-overflow', 'maximum_custom_depth_does_not_saturate_and_retry_forever', rp, lambda s: s.replace('state.output[base].and_then(|o| o.3.checked_add(1))', 'state.output[base].map(|o| o.3.saturating_add(1))'))
add('coordinator-unwind-stop', 'progress_panic_stops_workers_before_the_watchdog', rp, lambda s: s.replace('let _coordinator = UnwindStop(|| self.fail(ResolveError::Panic));', 'let _coordinator = ();'))
add('panic-error-kind', 'panicking_visitor_stops_idle_workers_before_watchdog', rp, lambda s: s.replace('let _unwind = UnwindStop(|| self.fail(ResolveError::Panic));', 'let _unwind = UnwindStop(|| self.fail(GitError::Cancelled.into()));'))
def first_duplicate(s):
    return region(s, '    fn prefer(', '\n}\nstruct Engine', lambda _: '    fn prefer(&mut self, oid: &ObjectId, index: usize, _depth: u16) {\n        if let Some(slot) = self.ref_slot(oid) && self.refs[slot].2.is_none() { self.refs[slot].2 = Some(index as u32); }\n    }')
add('shallowest-duplicate', 'shallowest_duplicate_wins_even_when_the_deep_copy_publishes_first', rp, first_duplicate)
add('profile-excludes-replays', 'trusted_index_restores_inflate_and_delta_profile_spans', rp, lambda s: s.replace('        if !_replay {\n            sley_core::fetch_profile::add_count(', '        if true {\n            sley_core::fetch_profile::add_count('), 'fetch-profile')
add('chain-local-workspace', 'chain_acceptance_is_independent_of_retention_and_scheduling', rp, lambda s: s.replace('if self.try_grow(&mut flight, bytes) {\n                    (flight, base)', 'if false {\n                    (flight, base)'))

def release_after_visit(s):
    return region(s, '    fn child<', '    // Shortest depth', lambda b: b.replace('        parent.release()?;\n','').replace('        let body = self.retain(&mut node, body)?;', '        if let Some(parent) = &node.parent { parent.release()?; }\n        let body = self.retain(&mut node, body)?;'))
add('dependent-release-before-visitor', 'last_dependent_releases_base_before_visiting_child', rp, release_after_visit)

# Round 11 (c-7723966812): every guard added or isolated in the final fix round.
def lib(name, test, path, mutate):
    add(name, 'resolved::tests::' + test, path, mutate, 'lib')
def overlong_discovery(s):
    s = s.replace('.min(d.header.size - before.1) as usize;', '.min(d.header.size - before.1 + 1) as usize;')
    return s.replace('            .map_err(|_| invalid("invalid pack zlib stream"))?;\n        if !checked {', '            .map_err(|_| invalid("invalid pack zlib stream"))?;\n        if z.total_out() > d.header.size {\n            return Err(invalid("pack declared size mismatch"));\n        }\n        if !checked {')
lib('zero-slack-discovery', 'discovery_never_decodes_past_the_charged_declared_size', rp, overlong_discovery)
add('chain-peak-admission', 'gate_contention_never_forces_a_replay_at_an_exact_one_step_gate', rp, lambda s: s.replace('self.admit(self.entries[index].peak)?', 'self.admit(self.entries[index].header.size)?'))
add('parked-waiter-cancel', flight_test, rp, lambda s: s.replace('        loop {\n            self.check()?;\n            if self.try_grow(&mut flight, bytes) {', '        loop {\n            if self.try_grow(&mut flight, bytes) {'))
add('parked-waiter-count', flight_test, rp, lambda s: s.replace('        let _parked = Parked::new(&self.metrics.waiting);\n', ''))
add('discovery-adler32', 'corrupt_adler32_is_rejected', rp, lambda s: s.replace('            .map_err(|_| invalid("invalid pack zlib stream"))?;', '            .unwrap_or(Status::StreamEnd);'))
add('pack-trailer', 'corrupt_pack_trailer_is_rejected', rp, lambda s: s.replace('if checksum.as_bytes() != &pack[end..] {', 'if false {'))
add('pack-version', 'unsupported_pack_version_is_rejected', rp, lambda s: s.replace('matches!(u32_be(&pack[4..8]), 2 | 3)', 'matches!(u32_be(&pack[4..8]), 2..=4)'))
add('reserved-type', 'reserved_pack_object_types_are_rejected', dp, lambda s: s.replace('        6 => PackObjectKind::OfsDelta,', '        0 | 5 => PackObjectKind::Blob,\n        6 => PackObjectKind::OfsDelta,'))
settle_check = '            self.check()?;\n            if !self.trusted {\n                resolve_op(self.metrics, self.limits.max_resolve_ops)?;'
lib('settle-cancel', 'cancellation_after_relaxation_stops_the_deferred_scan', rp, lambda s: s.replace(settle_check, settle_check.replace('            self.check()?;\n', '')))
add('settle-op', 'settling_charges_each_relaxation_batch_and_deferred_scan', rp, lambda s: s.replace(settle_check, settle_check.replace('                resolve_op(self.metrics, self.limits.max_resolve_ops)?;', '')))
lib('settle-relax-batch', 'settling_checks_cancellation_before_charging_or_scanning', rp, lambda s: s.replace('                self.settle_batch(i)?;\n', ''))
lib('settle-scan-batch', 'cancellation_after_relaxation_stops_the_deferred_scan', rp, lambda s: s.replace('            self.settle_batch(pos)?;\n', ''))

# Split cut (sley#268 after review 3): bounded resolution refuses external bases.
external_test = 'bounded_resolution_refuses_an_external_base_without_looking_it_up_or_charging_it'
add('external-base-no-lookup', external_test, rp, lambda s: s.replace('    if trusted {\n        // The pending REF map only shrinks.', '    if true {\n        // The pending REF map only shrinks.'))
add('external-base-typed', external_test, rp, lambda s: s.replace('            return Err(ResolveError::ExternalBaseUnsupported { witness_oid: *oid });\n', ''))
lib('exact-inflate-cap', 'exact_inflate_never_decodes_past_the_charged_size', pp, lambda s: s.replace('    output.resize(expected, 0);', '    output.resize(expected + 1, 0);'))

# r4 (c-7728022454). Run trusted_inflate_probe.rs separately at both revisions.
add('depth-only-policy', 'an_explicit_depth_limit_refuses_external_lookup', rp,
    lambda s: s.replace('self == Self::unlimited()',
                        'self == Self::unlimited().with_max_delta_depth(self.max_delta_depth)'))
add('unresolved-ref-witness', 'thin_chain_reports_the_unresolved_ref_witness_even_when_its_base_is_packed', rp,
    lambda s: s.replace('bounded pack resolution requires a self-contained pack (unresolved REF witness {witness_oid})',
                        'bounded pack resolution refuses external REF delta base {witness_oid}'))

results = []
try:
    for name, test, path, mutate, features in probes:
        if len(sys.argv) > 2 and name not in sys.argv[2:]: continue
        for p, s in original.items():
            if p.read_text() != s: p.write_text(s)
        changed = mutate(original[path])
        assert changed != original[path], name + ': mutation did not apply'
        path.write_text(changed)
        runenv = env.copy()
        if name == 'deprecated-atomic': runenv['RUSTFLAGS'] = '-D warnings'
        args = ['cargo', 'test', '--locked', '-p', 'sley-pack', '--test', 'resolved']
        if features == 'core-doc':
            args = ['cargo','test','--locked','-p','sley-core','--doc']
        elif features == 'lib':
            args = ['cargo', 'test', '--locked', '-p', 'sley-pack', '--lib']
        elif features: args += ['--features', features]
        args += [test, '--', '--nocapture'] if features == 'core-doc' else [test, '--', '--exact', '--nocapture']
        start = time.monotonic()
        logpath = scratch / (name + '.log')
        with logpath.open('w') as log:
            r = subprocess.run(args, env=runenv, stdout=log, stderr=subprocess.STDOUT, timeout=900)
        log = logpath.read_text()
        red = r.returncode == 101 and ('deprecated method' in log if name == 'deprecated-atomic' else 'FAILED' in log and 'could not compile' not in log)
        row = dict(probe=name, test=test, exit=r.returncode, RED=red, seconds=round(time.monotonic()-start, 2))
        results.append(row)
        (scratch / 'results.json').write_text(json.dumps(results, indent=2))
        print(json.dumps(row), flush=True)
        if not red: raise RuntimeError(name + ': expected executed RED missing')
finally:
    for p, s in original.items():
        if p.read_text() != s: p.write_text(s)
